//! 回复（P14，DESIGN.md §4.3 / §6 / §7.3）。
//!
//! - 回复上下文：定位原邮件、按需 MIME Fetch 线程头并缓存（identity-check）；
//!   缓存命中条件为 `internet_message_id IS NOT NULL` 且本地 `from_addr` 可解析为合法地址；
//! - 主题、收件人（Reply-To / From 回退、自身排除、Reply-All、显式覆盖）；
//! - 引用正文（纯文本 / HTML 精确格式）与 strict 正文 Fetch（错误 3/4/5 原样传播）；
//! - `References` / `In-Reply-To` 算法。
//!
//! 所有联网/凭据动作只通过传入的 `&dyn CommandTransport`；`dry_run = true` 时绝不调用它，
//! 也不写任何本地缓存。

use std::collections::HashSet;

use crate::address::parse_address_list;
use crate::eas::item_ops;
use crate::eas::status;
use crate::eas::transport::{self, CommandTransport};
use crate::error::{Error, Result};
use crate::html_text::html_to_text;
use crate::mime::{self, ThreadingHeaders};
use crate::service::read;
use crate::store::{
    HtmlUpdateOutcome, MessageIdentity, Store, StoredMessage, BODY_STATE_FULL, BODY_STATE_PARTIAL,
};
use crate::wbxml::tokens::{PAGE_AIRSYNC_BASE, PAGE_ITEM_OPERATIONS};
use crate::wbxml::{decode_strict, WbxmlNode, WbxmlValue};

/// 原邮件线程头不可用（dry-run 不 Fetch）时的 warning 文本。
pub fn threading_unavailable_warning(message_id: i64) -> String {
    format!(
        "threading headers for message {message_id} are not cached; dry-run will not fetch MIME \
         (In-Reply-To/References omitted)"
    )
}

/// dry-run 且本地 From 无效时的 warning 文本。
pub fn mime_from_unavailable_warning(message_id: i64) -> String {
    format!(
        "local From address for message {message_id} is invalid; MIME From was not fetched in dry-run"
    )
}

/// 回复上下文（原邮件线程头、解析后的 From/Reply-To 与原邮件摘要）。
#[derive(Debug, Clone)]
pub struct ReplyContext {
    /// 原邮件本地 message.id（输出 `reply_to_id`）。
    pub reply_to_id: i64,
    /// 原邮件 ServerId（输出 `original_server_id`）。
    pub original_server_id: String,
    /// 原邮件自身 Message-ID（`<...>`）；dry-run 无缓存时为 `None`。
    pub original_message_id: Option<String>,
    /// 新回复的 `In-Reply-To` 头值（= 原邮件 Message-ID）。
    pub in_reply_to: Option<String>,
    /// 新回复的 `References` 头 token 列表（算法见 [`build_reply_references`]）。
    pub references: Vec<String>,
    /// 线程头不可用（dry-run 且未缓存）。
    pub threading_unavailable: bool,
    /// 上下文阶段产生的 warning（按出现顺序，可能重复，由调用方统一去重）。
    pub warnings: Vec<String>,
    /// 引用/主地址使用的发件人：本地合法 From 优先，否则本次 MIME Fetch 的 From。
    pub resolved_from: Option<String>,
    /// 原邮件 Reply-To（唯一合法地址；缓存或本次 MIME Fetch）。
    pub reply_to_addr: Option<String>,
    /// 原邮件 received_at 原文。
    pub original_received_at: Option<String>,
    /// 原邮件主题（未加 `Re:`）。
    pub original_subject: Option<String>,
    /// 原邮件 To/Cc（本地原始列表，自动推导时再解析）。
    pub original_to: Vec<String>,
    pub original_cc: Vec<String>,
    /// 原邮件身份（identity-check 用）。
    pub identity: MessageIdentity,
    /// 原邮件所在文件夹 ServerId（Fetch 请求用）。
    pub folder_server_id: String,
    /// 上下文解析时的原邮件快照（正文 helper 使用）。
    pub original: StoredMessage,
}

/// 把 warning 按出现顺序合并去重（保持首次出现的文本与顺序）。
pub fn merge_warnings<I, S>(parts: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for part in parts {
        let text = part.as_ref();
        if !text.is_empty() && seen.insert(text.to_string()) {
            out.push(text.to_string());
        }
    }
    out
}

/// 合并多个 warning 列表（去重保序）。
pub fn combine_warnings(lists: &[Vec<String>]) -> Vec<String> {
    merge_warnings(lists.iter().flatten().map(String::as_str))
}

/// 解析本地 `--reply-to` id：必须是正整数（非 seq / ServerId 前缀）。
pub fn parse_local_message_id(raw: &str) -> Result<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(Error::InvalidInput(
            "--reply-to requires a positive local message id (integer), not a sequence number or ServerId"
                .to_string(),
        ));
    }
    let id = trimmed.parse::<i64>().map_err(|_| {
        Error::InvalidInput("--reply-to local message id is out of range".to_string())
    })?;
    if id <= 0 {
        return Err(Error::InvalidInput(
            "--reply-to requires a positive local message id (>= 1)".to_string(),
        ));
    }
    Ok(id)
}

/// 拒绝把草稿作为回复原邮件（`folder_type == 3`）。
pub fn reject_draft_origin(store: &Store, message: &StoredMessage) -> Result<()> {
    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })?;
    if folder.folder_type == crate::service::draft::DRAFT_FOLDER_TYPE {
        return Err(Error::InvalidInput(format!(
            "message {} is a draft and cannot be used as a reply target",
            message.id
        )));
    }
    Ok(())
}

/// 解析 `--reply-to <LOCAL_ID>`：正整数、属于当前账号、非草稿。
pub fn resolve_local_message_for_reply(
    store: &Store,
    account_id: i64,
    raw: &str,
) -> Result<StoredMessage> {
    let id = parse_local_message_id(raw)?;
    let message = store.get_message_for_account(account_id, id)?.ok_or_else(|| {
        Error::Config(format!(
            "local message id {id} was not found for the current account; run `eas-cli sync` and `eas-cli list` to see local ids"
        ))
    })?;
    reject_draft_origin(store, &message)?;
    Ok(message)
}

/// 从本地 `from_addr` 文本中取出合法裸地址（恰好一个合法地址且无非法项）。
pub fn extract_single_address(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = parse_address_list(raw);
    if !parsed.invalid.is_empty() || parsed.addresses.len() != 1 {
        return None;
    }
    parsed.addresses.into_iter().next()
}

/// 解析原邮件的 `Reply-To` / `From`（用于 MIME 线程头解析结果的上下文）。
fn resolved_local_from(message: &StoredMessage) -> Option<String> {
    extract_single_address(message.from_addr.as_deref())
}

/// 解析显式 CLI 地址参数（每个 flag 的整串交给共享解析器；任一非法项 → InvalidInput）。
///
/// `None` 表示未提供该 flag；`Some(&["".to_string()])` 表示显式空值（返回 `Some(vec![])`）。
/// 错误信息不包含原始地址值。
pub fn parse_explicit_override(
    field: &str,
    values: Option<&[String]>,
) -> Result<Option<Vec<String>>> {
    let Some(values) = values else {
        return Ok(None);
    };
    let mut addresses = Vec::new();
    let mut invalid_count = 0usize;
    for value in values {
        let parsed = parse_address_list(value);
        invalid_count += parsed.invalid.len();
        addresses.extend(parsed.addresses);
    }
    if invalid_count > 0 {
        return Err(Error::InvalidInput(format!(
            "invalid address in {field} ({invalid_count} invalid item(s))"
        )));
    }
    Ok(Some(addresses))
}

/// 解析显式收件人列表（`--bcc` 等不需要区分 optional 的场景）。
pub fn parse_explicit_addresses(field: &str, values: &[String]) -> Result<Vec<String>> {
    Ok(parse_explicit_override(field, Some(values))?.unwrap_or_default())
}

fn normalize_self_address(email: &str) -> String {
    extract_single_address(Some(email))
        .unwrap_or_else(|| email.trim().to_string())
        .to_ascii_lowercase()
}

fn is_self(address: &str, self_lower: &str) -> bool {
    address.to_ascii_lowercase() == self_lower
}

/// 解析自动推导的一个原始地址列表（非法项跳过并累加 warning；排除自身；大小写不敏感去重）。
fn parse_auto_list(
    raw_items: &[String],
    label: &str,
    self_lower: &str,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in raw_items {
        let parsed = parse_address_list(item);
        if !parsed.invalid.is_empty() {
            for _ in parsed.invalid {
                warnings.push(format!("skipped invalid address item in original {label}"));
            }
        }
        for address in parsed.addresses {
            if is_self(&address, self_lower) {
                continue;
            }
            let key = address.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(address);
            }
        }
    }
    out
}

/// 自动推导得到的收件人。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplyRecipients {
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub warnings: Vec<String>,
}

/// 按 DESIGN §7.3 推导收件人。
///
/// - `all = false`：单回复（Reply-To 优先，否则 From；排除自身；回退原 To；Cc 唯一例外）；
/// - `all = true`：Reply-All（主地址 + 原 To / 原 Cc，排除自身、去重、Cc 移除 To 中地址）；
/// - `to_override` / `cc_override`：显式覆盖（`Some(vec![])` 为显式清空，不参与排除/去重）；
/// - `allow_empty_after_explicit`：仅 `draft new --reply-to` 为 true；自动推导全空仍拒绝，
///   显式清空非空自动结果后允许最终为空；
/// - `has_bcc`：最终 To/Cc/Bcc 全为空才拒绝；仅 `--bcc` 提供收件人时允许。
pub fn derive_recipients(
    ctx: &ReplyContext,
    self_email: &str,
    all: bool,
    to_override: Option<Vec<String>>,
    cc_override: Option<Vec<String>>,
    allow_empty_after_explicit: bool,
    has_bcc: bool,
) -> Result<ReplyRecipients> {
    let self_lower = normalize_self_address(self_email);
    let mut warnings = Vec::new();
    let reply_to = extract_single_address(ctx.reply_to_addr.as_deref());
    let from = extract_single_address(ctx.resolved_from.as_deref());
    let primary = reply_to.as_deref().or(from.as_deref());

    let (auto_to, auto_cc) = if all {
        let mut to: Vec<String> = Vec::new();
        let mut to_seen: HashSet<String> = HashSet::new();
        if let Some(primary) = primary {
            if !is_self(primary, &self_lower) {
                let key = primary.to_ascii_lowercase();
                if to_seen.insert(key) {
                    to.push(primary.to_string());
                }
            }
        }
        for address in parse_auto_list(&ctx.original_to, "To", &self_lower, &mut warnings) {
            let key = address.to_ascii_lowercase();
            if to_seen.insert(key) {
                to.push(address);
            }
        }
        let to_lower: HashSet<String> = to.iter().map(|a| a.to_ascii_lowercase()).collect();
        let mut cc = Vec::new();
        let mut cc_seen: HashSet<String> = HashSet::new();
        for address in parse_auto_list(&ctx.original_cc, "Cc", &self_lower, &mut warnings) {
            let key = address.to_ascii_lowercase();
            if to_lower.contains(&key) {
                continue;
            }
            if cc_seen.insert(key) {
                cc.push(address);
            }
        }
        (to, cc)
    } else {
        let mut to = Vec::new();
        let mut fallback_used = false;
        if let Some(primary) = primary {
            if !is_self(primary, &self_lower) {
                to.push(primary.to_string());
            } else {
                fallback_used = true;
            }
        } else {
            fallback_used = true;
        }
        let mut cc = Vec::new();
        if fallback_used {
            to = parse_auto_list(&ctx.original_to, "To", &self_lower, &mut warnings);
            if to.is_empty() {
                cc = parse_auto_list(&ctx.original_cc, "Cc", &self_lower, &mut warnings);
            }
        }
        (to, cc)
    };

    let auto_empty = auto_to.is_empty() && auto_cc.is_empty();
    let to = match to_override {
        Some(values) => values,
        None => auto_to,
    };
    let cc = match cc_override {
        Some(values) => values,
        None => auto_cc,
    };
    // 显式覆盖不参与自身排除/去重，但保持原顺序。
    if to.is_empty() && cc.is_empty() && !has_bcc {
        if auto_empty {
            return Err(Error::InvalidInput(
                "no recipients could be derived from the original message; pass explicit --to/--cc/--bcc"
                    .to_string(),
            ));
        }
        if !allow_empty_after_explicit {
            return Err(Error::InvalidInput(
                "message has no recipients (To/Cc/Bcc); pass --to/--cc/--bcc".to_string(),
            ));
        }
    }
    Ok(ReplyRecipients { to, cc, warnings })
}

/// 回复主题：显式主题原样；否则 `Re:` 幂等。
pub fn reply_subject(original_subject: Option<&str>) -> String {
    let original = original_subject.unwrap_or("");
    let trimmed = original.trim_start();
    if trimmed
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("re:"))
    {
        original.to_string()
    } else if !original.is_empty() {
        format!("Re: {original}")
    } else {
        "Re:".to_string()
    }
}

/// 计算新回复的 `References` 列表。
///
/// 基链：原 `references`（非空时只用它，不再插入原 `in_reply_to`）；否则原
/// `in_reply_to` 非空 → `[in_reply_to]`；否则空。末尾追加原 `Message-ID`（已存在不追加），
/// 全程去重保序。
pub fn build_reply_references(
    original_references: &[String],
    original_in_reply_to: Option<&str>,
    original_message_id: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if !original_references.is_empty() {
        for token in original_references {
            if seen.insert(token.clone()) {
                out.push(token.clone());
            }
        }
    } else if let Some(token) = original_in_reply_to {
        if seen.insert(token.to_string()) {
            out.push(token.to_string());
        }
    }
    if let Some(token) = original_message_id {
        if seen.insert(token.to_string()) {
            out.push(token.to_string());
        }
    }
    out
}

fn message_identity_changed_error(expected: &MessageIdentity) -> Error {
    Error::Config(format!(
        "message {} no longer exists or has changed locally; run `eas-cli sync` and retry",
        expected.message_id
    ))
}

/// 构造/读取回复上下文。
///
/// - 非 dry-run 且缓存命中（`internet_message_id` 非 NULL 且本地 From 合法）：不 Fetch；
/// - 否则非 dry-run：`ItemOperations MIME Fetch`（`post_limited` 64 MiB）→ 严格解析 →
///   identity-check 回写 4 个缓存列；MIME From 只进上下文、不写 schema；
/// - dry-run：零网络、零缓存写入；无缓存时 `threading_unavailable = true` + warning；
///   缓存存在但本地 From 无效时保持 `threading_unavailable = false` + MIME From warning。
pub fn build_context(
    store: &Store,
    transport: &dyn CommandTransport,
    account_id: i64,
    message: &StoredMessage,
    dry_run: bool,
) -> Result<ReplyContext> {
    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })?;
    let identity = MessageIdentity::new(account_id, message);
    read::require_message_exact(store, &identity)?;

    let local_from = resolved_local_from(message);
    let cache_has_message_id = message.internet_message_id.is_some();
    let local_from_valid = local_from.is_some();
    let cache_hit = cache_has_message_id && local_from_valid;

    let mut warnings = Vec::new();
    let (
        original_message_id,
        original_in_reply_to,
        original_references,
        reply_to_addr,
        mime_from,
        threading_unavailable,
    ) = if dry_run {
        if !cache_has_message_id {
            warnings.push(threading_unavailable_warning(message.id));
            (None, None, Vec::new(), None, None, true)
        } else {
            if !local_from_valid {
                warnings.push(mime_from_unavailable_warning(message.id));
            }
            (
                message.internet_message_id.clone(),
                message.in_reply_to.clone(),
                message.references_tokens(),
                message.reply_to_addr.clone(),
                None,
                false,
            )
        }
    } else if cache_hit {
        (
            message.internet_message_id.clone(),
            message.in_reply_to.clone(),
            message.references_tokens(),
            message.reply_to_addr.clone(),
            None,
            false,
        )
    } else {
        let request = item_ops::build_fetch_mime_request(&folder.server_id, &message.server_id)?;
        let response = transport.post_limited(
            "ItemOperations",
            &request,
            true,
            transport::MAX_MIME_FETCH_RESPONSE_BYTES,
        )?;
        let mime_text = item_ops::parse_fetch_mime_response(&response)?;
        let headers: ThreadingHeaders = mime::parse_threading_headers(&mime_text)?;
        let references_header = if headers.references.is_empty() {
            None
        } else {
            Some(headers.references.join(" "))
        };
        let updated = store.update_message_threading_headers(
            &identity,
            &headers.message_id,
            headers.in_reply_to.as_deref(),
            references_header.as_deref(),
            headers.reply_to_addr.as_deref(),
        )?;
        if !updated {
            return Err(message_identity_changed_error(&identity));
        }
        (
            Some(headers.message_id),
            headers.in_reply_to,
            headers.references,
            headers.reply_to_addr,
            headers.from_addr,
            false,
        )
    };

    let resolved_from = local_from.or(mime_from);
    let new_in_reply_to = original_message_id.clone();
    let references = build_reply_references(
        &original_references,
        original_in_reply_to.as_deref(),
        original_message_id.as_deref(),
    );

    Ok(ReplyContext {
        reply_to_id: message.id,
        original_server_id: message.server_id.clone(),
        original_message_id,
        in_reply_to: new_in_reply_to,
        references,
        threading_unavailable,
        warnings,
        resolved_from,
        reply_to_addr,
        original_received_at: message.received_at.clone(),
        original_subject: message.subject.clone(),
        original_to: message.to_addrs.clone(),
        original_cc: message.cc_addrs.clone(),
        identity,
        folder_server_id: folder.server_id,
        original: message.clone(),
    })
}

// ---------------------------------------------------------------------------
// strict 正文 Fetch
// ---------------------------------------------------------------------------

/// 引用正文获取结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuoteBodyOutcome {
    /// 可用于引用的规范化前正文（纯文本；HTML-only 时已转文本）。
    pub body: Option<String>,
    pub warnings: Vec<String>,
}

struct StrictBodyResponse {
    data: Option<String>,
    truncated: bool,
}

fn require_text_only<'a>(node: &'a WbxmlNode, what: &str) -> Result<&'a str> {
    if !node.children.is_empty() {
        return Err(Error::Protocol(format!("{what} contains child elements")));
    }
    match &node.value {
        WbxmlValue::Text(text) => Ok(text.as_str()),
        WbxmlValue::Opaque(_) => Err(Error::Protocol(format!("{what} is not text"))),
        WbxmlValue::None => Err(Error::Protocol(format!("{what} is empty"))),
    }
}

fn parse_strict_status(text: &str, what: &str) -> Result<u16> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(Error::Protocol(format!("{what} has invalid Status value")));
    }
    trimmed
        .parse::<u16>()
        .map_err(|_| Error::Protocol(format!("{what} has invalid Status value")))
}

fn parse_strict_bool(node: &WbxmlNode, what: &str) -> Result<bool> {
    if !node.children.is_empty() {
        return Err(Error::Protocol(format!("{what} contains child elements")));
    }
    let raw = match &node.value {
        WbxmlValue::Text(text) => text.trim(),
        WbxmlValue::None => return Ok(true),
        WbxmlValue::Opaque(_) => return Err(Error::Protocol(format!("{what} is not text"))),
    };
    match raw.to_ascii_lowercase().as_str() {
        "" | "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(Error::Protocol(format!("{what} has invalid boolean value"))),
    }
}

/// 严格解析正文 Fetch 响应（只接受期望的 `Body/Type`；Text/Opaque 严格 UTF-8）。
///
/// Status 非 1 / WBXML 错误 / 类型不匹配 / 非法 UTF-8 均返回 [`Error::Protocol`]；
/// Data 缺失或为空返回 `data = None`（由调用方按可恢复空正文处理）。错误不含响应内容。
fn parse_strict_body_response(bytes: &[u8], expected_type: u8) -> Result<StrictBodyResponse> {
    if bytes.is_empty() {
        return Err(Error::Protocol(
            "ItemOperations Fetch response is empty".to_string(),
        ));
    }
    let nodes = decode_strict(bytes)
        .map_err(|err| Error::Protocol(format!("invalid ItemOperations WBXML response: {err}")))?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_ITEM_OPERATIONS && node.name == Some("ItemOperations"))
        .ok_or_else(|| {
            Error::Protocol("ItemOperations response missing ItemOperations element".to_string())
        })?;
    let top_status_node = root
        .child_named(PAGE_ITEM_OPERATIONS, "Status")
        .ok_or_else(|| Error::Protocol("ItemOperations response missing Status".to_string()))?;
    let top_status_text = require_text_only(top_status_node, "ItemOperations Status")?;
    let top_status = parse_strict_status(top_status_text, "ItemOperations Status")?;
    status::ensure_success("ItemOperations", top_status)?;

    let fetch = root
        .child_named(PAGE_ITEM_OPERATIONS, "Response")
        .and_then(|response| response.child_named(PAGE_ITEM_OPERATIONS, "Fetch"))
        .ok_or_else(|| {
            Error::Protocol("ItemOperations response missing Response/Fetch".to_string())
        })?;
    if let Some(fetch_status_node) = fetch.child_named(PAGE_ITEM_OPERATIONS, "Status") {
        let text = require_text_only(fetch_status_node, "ItemOperations Fetch Status")?;
        let code = parse_strict_status(text, "ItemOperations Fetch Status")?;
        status::ensure_success("ItemOperations Fetch", code)?;
    }
    let properties = fetch
        .child_named(PAGE_ITEM_OPERATIONS, "Properties")
        .ok_or_else(|| {
            Error::Protocol("ItemOperations Fetch response missing Properties".to_string())
        })?;
    let body = properties
        .child_named(PAGE_AIRSYNC_BASE, "Body")
        .ok_or_else(|| {
            Error::Protocol("ItemOperations Fetch response missing AirSyncBase:Body".to_string())
        })?;
    let type_node = body
        .child_named(PAGE_AIRSYNC_BASE, "Type")
        .ok_or_else(|| Error::Protocol("AirSyncBase:Body missing Type".to_string()))?;
    let type_text = require_text_only(type_node, "AirSyncBase:Body Type")?;
    let body_type = type_text.trim().parse::<u8>().map_err(|_| {
        Error::Protocol(
            "AirSyncBase:Body has invalid Type (expected requested body type)".to_string(),
        )
    })?;
    if body_type != expected_type {
        return Err(Error::Protocol(format!(
            "AirSyncBase:Body Type is {body_type}, expected {expected_type}"
        )));
    }
    let truncated = match body.child_named(PAGE_AIRSYNC_BASE, "Truncated") {
        Some(node) => parse_strict_bool(node, "AirSyncBase:Body Truncated")?,
        None => false,
    };
    let data = match body.child_named(PAGE_AIRSYNC_BASE, "Data") {
        None => None,
        Some(node) => {
            if !node.children.is_empty() {
                return Err(Error::Protocol(
                    "AirSyncBase:Body Data contains child elements".to_string(),
                ));
            }
            let text = match &node.value {
                WbxmlValue::Text(text) => text.clone(),
                WbxmlValue::Opaque(raw) => String::from_utf8(raw.clone()).map_err(|_| {
                    Error::Protocol("AirSyncBase:Body Data is not valid UTF-8 text".to_string())
                })?,
                WbxmlValue::None => String::new(),
            };
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        }
    };
    Ok(StrictBodyResponse { data, truncated })
}

fn fetch_body_type(
    transport: &dyn CommandTransport,
    folder_server_id: &str,
    server_id: &str,
    body_type: u8,
) -> Result<StrictBodyResponse> {
    let request = match body_type {
        item_ops::BODY_TYPE_TEXT => {
            item_ops::build_fetch_body_request_default(folder_server_id, server_id)?
        }
        item_ops::BODY_TYPE_HTML => {
            item_ops::build_fetch_html_body_request_default(folder_server_id, server_id)?
        }
        other => {
            return Err(Error::InvalidInput(format!(
                "unsupported body fetch type {other}"
            )))
        }
    };
    let response = transport.post_without_response_snippet("ItemOperations", &request, true)?;
    parse_strict_body_response(&response, body_type)
}

/// 按回复选项获取引用原文；`no_quote = true` 时不访问正文、不 Fetch、无 warning。
pub fn quote_body_for_reply(
    store: &Store,
    transport: &dyn CommandTransport,
    ctx: &ReplyContext,
    dry_run: bool,
    no_quote: bool,
) -> Result<QuoteBodyOutcome> {
    if no_quote {
        return Ok(QuoteBodyOutcome::default());
    }
    fetch_quote_body(store, transport, ctx, dry_run)
}

/// 获取引用原文：
///
/// - 本地 `body_state=full` 且非空文本优先（不 Fetch）；
/// - dry-run：只用本地已有 `body_text`（含 partial），否则省略引用并 warning；
///   不 Fetch、不写缓存；
/// - 非 dry-run：已知 S/MIME 加密且本地无 full 文本 → None + warning（不 Fetch）；
///   否则 strict Fetch Type=1；为空/缺失再 Fetch Type=2 并用 `html_text` 转文本；
///   Auth/Network/Protocol 错误原样传播；成功写入缓存前做 identity-check。
pub fn fetch_quote_body(
    store: &Store,
    transport: &dyn CommandTransport,
    ctx: &ReplyContext,
    dry_run: bool,
) -> Result<QuoteBodyOutcome> {
    let message = &ctx.original;
    let local_text = message
        .body_text
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_string);

    if !dry_run && message.body_state == BODY_STATE_FULL {
        if let Some(text) = local_text {
            return Ok(QuoteBodyOutcome {
                body: Some(text),
                warnings: Vec::new(),
            });
        }
    }

    if dry_run {
        if let Some(text) = local_text {
            return Ok(QuoteBodyOutcome {
                body: Some(text),
                warnings: Vec::new(),
            });
        }
        return Ok(QuoteBodyOutcome {
            body: None,
            warnings: vec![format!(
                "original body for message {} is unavailable locally; dry-run will not fetch it \
                 (quote omitted)",
                message.id
            )],
        });
    }

    if read::is_smime_encrypted(message) {
        return Ok(QuoteBodyOutcome {
            body: None,
            warnings: vec![format!(
                "message {} is S/MIME encrypted; original body cannot be fetched for quoting",
                message.id
            )],
        });
    }

    read::require_message_exact(store, &ctx.identity)?;

    let plain = fetch_body_type(
        transport,
        &ctx.folder_server_id,
        &message.server_id,
        item_ops::BODY_TYPE_TEXT,
    )?;
    // Fetch 期间原邮件可能变化；响应解析成功后要求身份仍精确匹配。
    read::require_message_exact(store, &ctx.identity)?;

    if let Some(text) = plain.data {
        let mut warnings = Vec::new();
        if plain.truncated {
            warnings.push(format!(
                "fetched body for message {} is truncated; quote may be incomplete",
                message.id
            ));
            let updated =
                store.update_message_body_with_state(&ctx.identity, &text, BODY_STATE_PARTIAL)?;
            if !updated {
                return Err(message_identity_changed_error(&ctx.identity));
            }
        } else {
            let updated = store.update_message_body(&ctx.identity, &text)?;
            if !updated {
                return Err(message_identity_changed_error(&ctx.identity));
            }
        }
        return Ok(QuoteBodyOutcome {
            body: Some(text),
            warnings,
        });
    }

    if plain.truncated {
        return Ok(QuoteBodyOutcome {
            body: None,
            warnings: vec![format!(
                "fetched body for message {} is truncated and has no usable text; quote omitted",
                message.id
            )],
        });
    }

    // 纯文本缺失/为空 → 尝试 HTML（Type=2），转纯文本后引用。
    let html = fetch_body_type(
        transport,
        &ctx.folder_server_id,
        &message.server_id,
        item_ops::BODY_TYPE_HTML,
    )?;
    read::require_message_exact(store, &ctx.identity)?;
    let Some(html_text) = html.data else {
        return Ok(QuoteBodyOutcome {
            body: None,
            warnings: vec![format!(
                "original body for message {} is unavailable: fetched body is missing or empty \
                 (quote omitted)",
                message.id
            )],
        });
    };
    let text = html_to_text(&html_text);
    let state = if html.truncated {
        BODY_STATE_PARTIAL
    } else {
        BODY_STATE_FULL
    };
    if text.trim().is_empty() {
        match store.update_message_html(&ctx.identity, &html_text, state)? {
            HtmlUpdateOutcome::Updated | HtmlUpdateOutcome::SkippedBlank => {}
            HtmlUpdateOutcome::NotFound => {
                return Err(message_identity_changed_error(&ctx.identity));
            }
        }
        return Ok(QuoteBodyOutcome {
            body: None,
            warnings: vec![format!(
                "fetched HTML body for message {} has no readable text; quote omitted",
                message.id
            )],
        });
    }
    match store.update_message_html_and_body(&ctx.identity, &html_text, state, &text, state)? {
        HtmlUpdateOutcome::Updated => {}
        HtmlUpdateOutcome::SkippedBlank => {
            return Err(Error::Db(format!(
                "message {} returned blank HTML while caching HTML body",
                message.id
            )));
        }
        HtmlUpdateOutcome::NotFound => {
            return Err(message_identity_changed_error(&ctx.identity));
        }
    }
    let mut warnings = Vec::new();
    if html.truncated {
        warnings.push(format!(
            "fetched HTML body for message {} is truncated; quote may be incomplete",
            message.id
        ));
    }
    Ok(QuoteBodyOutcome {
        body: Some(text),
        warnings,
    })
}

// ---------------------------------------------------------------------------
// 引用正文格式
// ---------------------------------------------------------------------------

fn normalize_newlines(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    out
}

fn normalized_quote_lines(source: &str) -> Vec<String> {
    let normalized = normalize_newlines(source);
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_string).collect();
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    lines
}

fn escape_html_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// 生成引用块（纯文本或 HTML）；`quote_source` 必须非空。
pub fn build_quote_block(
    quote_source: &str,
    html: bool,
    received_at: Option<&str>,
    resolved_from: Option<&str>,
) -> String {
    let date = received_at.unwrap_or("(unknown date)");
    let from = resolved_from.unwrap_or("(unknown sender)");
    let lines = normalized_quote_lines(quote_source);
    if html {
        let escaped_date = escape_html_text(date);
        let escaped_from = escape_html_text(from);
        let escaped_lines = lines
            .iter()
            .map(|line| escape_html_text(line))
            .collect::<Vec<_>>()
            .join("<br>");
        format!(
            "<p>On {escaped_date}, {escaped_from} wrote:</p><blockquote>{escaped_lines}</blockquote>"
        )
    } else {
        let mut out = format!("On {date}, {from} wrote:");
        for line in &lines {
            if line.is_empty() {
                out.push_str("\n>");
            } else {
                out.push_str("\n> ");
                out.push_str(line);
            }
        }
        out
    }
}

/// 构造最终回复正文（纯文本 / HTML 精确格式）。
///
/// - 纯文本：用户正文非空 → `{规范化正文}\n\n{quote}`；空/None → 只输出 quote；
/// - HTML：用户正文（原样 HTML，CRLF→LF）后接 `<br><br>{quote_html}`；空 → 只输出 quote；
/// - `no_quote = true`：只输出用户正文（None 视为空串）。
pub fn compose_reply_body(
    user_body: Option<&str>,
    quote_source: Option<&str>,
    html: bool,
    no_quote: bool,
    received_at: Option<&str>,
    resolved_from: Option<&str>,
) -> String {
    let user = normalize_newlines(user_body.unwrap_or(""));
    let quote = if no_quote {
        None
    } else {
        quote_source
            .filter(|source| !source.trim().is_empty())
            .map(|source| build_quote_block(source, html, received_at, resolved_from))
    };
    match (user.is_empty(), quote) {
        (true, Some(quote)) => quote,
        (true, None) => String::new(),
        (false, Some(quote)) => {
            if html {
                format!("{user}<br><br>{quote}")
            } else {
                format!("{user}\n\n{quote}")
            }
        }
        (false, None) => user,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::{Folder, PresentFields};
    use crate::eas::transport::CommandTransport;
    use crate::service::draft::DRAFT_FOLDER_TYPE;
    use crate::store::{
        NewMessage, StoredFolder, BODY_STATE_IMPORT_INCOMPLETE, BODY_STATE_MISSING,
    };
    use crate::wbxml::encode;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_IO: u8 = PAGE_ITEM_OPERATIONS;
    const PAGE_ASB: u8 = PAGE_AIRSYNC_BASE;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-reply-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = fs::remove_dir_all(&dir);
            let path = dir.join("eas.db");
            Self { dir, path }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup(name: &str) -> (TempDb, Store, i64, StoredFolder) {
        let db = TempDb::new(name);
        let store = Store::open(&db.path).unwrap();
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
        let folder = folders.into_iter().next().unwrap();
        (db, store, account_id, folder)
    }

    fn setup_with_draft_folder(name: &str) -> (TempDb, Store, i64, StoredFolder, StoredFolder) {
        let db = TempDb::new(name);
        let store = Store::open(&db.path).unwrap();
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
                &[
                    Folder {
                        server_id: "1".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "收件箱".to_string(),
                        folder_type: 2,
                    },
                    Folder {
                        server_id: "2".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "草稿箱".to_string(),
                        folder_type: DRAFT_FOLDER_TYPE,
                    },
                ],
            )
            .unwrap();
        let inbox = folders[0].clone();
        let drafts = folders[1].clone();
        (db, store, account_id, inbox, drafts)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_message(
        store: &Store,
        folder_id: i64,
        server_id: &str,
        subject: Option<&str>,
        from_addr: Option<&str>,
        to: &[&str],
        cc: &[&str],
        body_text: Option<&str>,
        body_state: &str,
        received_at: Option<&str>,
        smime: Option<&str>,
    ) -> i64 {
        store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: subject.map(str::to_string),
                    from_addr: from_addr.map(str::to_string),
                    to_addrs: to.iter().map(|value| value.to_string()).collect(),
                    cc_addrs: cc.iter().map(|value| value.to_string()).collect(),
                    received_at: received_at.map(str::to_string),
                    read: false,
                    importance: 1,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: body_text.map(str::to_string),
                    body_state: body_state.to_string(),
                    has_attachments: false,
                    smime: smime.map(str::to_string),
                    attachments: vec![],
                    present: PresentFields::all(),
                },
            )
            .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn cache_threading(
        store: &Store,
        account_id: i64,
        message_id: i64,
        internet_message_id: &str,
        in_reply_to: Option<&str>,
        references_header: Option<&str>,
        reply_to_addr: Option<&str>,
    ) {
        let message = store.get_message(message_id).unwrap().unwrap();
        let identity = MessageIdentity::new(account_id, &message);
        assert!(store
            .update_message_threading_headers(
                &identity,
                internet_message_id,
                in_reply_to,
                references_header,
                reply_to_addr,
            )
            .unwrap());
    }

    enum MockReply {
        Ok(Vec<u8>),
        Err(Error),
    }

    type LimitedCall = (String, Vec<u8>, bool, usize);

    struct MockTransport {
        post_replies: RefCell<VecDeque<MockReply>>,
        limited_replies: RefCell<VecDeque<MockReply>>,
        post_calls: RefCell<Vec<(String, Vec<u8>, bool)>>,
        limited_calls: RefCell<Vec<LimitedCall>>,
    }

    impl MockTransport {
        fn new() -> Self {
            Self {
                post_replies: RefCell::new(VecDeque::new()),
                limited_replies: RefCell::new(VecDeque::new()),
                post_calls: RefCell::new(Vec::new()),
                limited_calls: RefCell::new(Vec::new()),
            }
        }

        fn with_post(self, reply: MockReply) -> Self {
            self.post_replies.borrow_mut().push_back(reply);
            self
        }

        fn with_posts(mut self, replies: Vec<MockReply>) -> Self {
            self.post_replies = RefCell::new(VecDeque::from(replies));
            self
        }

        fn with_limited(self, reply: MockReply) -> Self {
            self.limited_replies.borrow_mut().push_back(reply);
            self
        }

        fn post_calls(&self) -> Vec<(String, Vec<u8>, bool)> {
            self.post_calls.borrow().clone()
        }

        fn limited_calls(&self) -> Vec<(String, Vec<u8>, bool, usize)> {
            self.limited_calls.borrow().clone()
        }
    }

    impl CommandTransport for MockTransport {
        fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
            self.post_calls
                .borrow_mut()
                .push((cmd.to_string(), body.to_vec(), idempotent));
            match self
                .post_replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    MockReply::Err(Error::Config("unexpected post call".to_string()))
                }) {
                MockReply::Ok(bytes) => Ok(bytes),
                MockReply::Err(err) => Err(err),
            }
        }

        fn post_limited(
            &self,
            cmd: &str,
            body: &[u8],
            idempotent: bool,
            max_response_bytes: usize,
        ) -> Result<Vec<u8>> {
            self.limited_calls.borrow_mut().push((
                cmd.to_string(),
                body.to_vec(),
                idempotent,
                max_response_bytes,
            ));
            match self
                .limited_replies
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    MockReply::Err(Error::Config("unexpected post_limited call".to_string()))
                }) {
                MockReply::Ok(bytes) => Ok(bytes),
                MockReply::Err(err) => Err(err),
            }
        }
    }

    fn mime_response(mime: &str) -> Vec<u8> {
        let body = WbxmlNode::with_children(
            PAGE_ASB,
            "Body",
            vec![
                WbxmlNode::text(PAGE_ASB, "Type", "4"),
                WbxmlNode::text(PAGE_ASB, "Data", mime),
            ],
        );
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Properties", vec![body]),
            ],
        );
        let response = WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]);
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![WbxmlNode::text(PAGE_IO, "Status", "1"), response],
        );
        encode(&root).expect("encode MIME response")
    }

    fn body_response(
        top_status: &str,
        fetch_status: Option<&str>,
        body_type: Option<&str>,
        truncated: Option<&str>,
        data: Option<WbxmlNode>,
    ) -> Vec<u8> {
        body_response_with_truncated_node(
            top_status,
            fetch_status,
            body_type,
            truncated.map(|value| WbxmlNode::text(PAGE_ASB, "Truncated", value)),
            data,
        )
    }

    fn body_response_with_truncated_node(
        top_status: &str,
        fetch_status: Option<&str>,
        body_type: Option<&str>,
        truncated: Option<WbxmlNode>,
        data: Option<WbxmlNode>,
    ) -> Vec<u8> {
        let mut children = Vec::new();
        if let Some(body_type) = body_type {
            children.push(WbxmlNode::text(PAGE_ASB, "Type", body_type));
        }
        if let Some(truncated) = truncated {
            children.push(truncated);
        }
        if let Some(data) = data {
            children.push(data);
        }
        let body = WbxmlNode::with_children(PAGE_ASB, "Body", children);
        let mut fetch_children = Vec::new();
        if let Some(fetch_status) = fetch_status {
            fetch_children.push(WbxmlNode::text(PAGE_IO, "Status", fetch_status));
        }
        fetch_children.push(WbxmlNode::with_children(PAGE_IO, "Properties", vec![body]));
        let fetch = WbxmlNode::with_children(PAGE_IO, "Fetch", fetch_children);
        let response = WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]);
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![WbxmlNode::text(PAGE_IO, "Status", top_status), response],
        );
        encode(&root).expect("encode body response")
    }

    fn text_response(
        top_status: &str,
        fetch_status: Option<&str>,
        body_type: Option<&str>,
        truncated: Option<&str>,
        text: Option<&str>,
    ) -> Vec<u8> {
        body_response(
            top_status,
            fetch_status,
            body_type,
            truncated,
            text.map(|value| WbxmlNode::text(PAGE_ASB, "Data", value)),
        )
    }

    fn context_for(store: &Store, account_id: i64, message_id: i64) -> ReplyContext {
        let message = store.get_message(message_id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        ReplyContext {
            reply_to_id: message.id,
            original_server_id: message.server_id.clone(),
            original_message_id: message.internet_message_id.clone(),
            in_reply_to: message.internet_message_id.clone(),
            references: Vec::new(),
            threading_unavailable: false,
            warnings: Vec::new(),
            resolved_from: resolved_local_from(&message),
            reply_to_addr: message.reply_to_addr.clone(),
            original_received_at: message.received_at.clone(),
            original_subject: message.subject.clone(),
            original_to: message.to_addrs.clone(),
            original_cc: message.cc_addrs.clone(),
            identity: MessageIdentity::new(account_id, &message),
            folder_server_id: folder.server_id,
            original: message,
        }
    }

    fn dummy_message() -> StoredMessage {
        StoredMessage {
            id: 1,
            folder_id: 1,
            server_id: "1:x".to_string(),
            subject: None,
            from_addr: None,
            to_addrs: Vec::new(),
            cc_addrs: Vec::new(),
            received_at: None,
            read: false,
            importance: 1,
            message_class: None,
            body_text: None,
            body_state: BODY_STATE_MISSING.to_string(),
            body_html: None,
            html_state: BODY_STATE_MISSING.to_string(),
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

    fn recipients_context(
        reply_to: Option<&str>,
        from: Option<&str>,
        to: &[&str],
        cc: &[&str],
    ) -> ReplyContext {
        ReplyContext {
            reply_to_id: 1,
            original_server_id: "1:x".to_string(),
            original_message_id: Some("<orig@example.com>".to_string()),
            in_reply_to: Some("<orig@example.com>".to_string()),
            references: vec!["<orig@example.com>".to_string()],
            threading_unavailable: false,
            warnings: Vec::new(),
            resolved_from: from.map(str::to_string),
            reply_to_addr: reply_to.map(str::to_string),
            original_received_at: Some("2026-12-20T10:00:00Z".to_string()),
            original_subject: Some("Hello".to_string()),
            original_to: to.iter().map(|value| value.to_string()).collect(),
            original_cc: cc.iter().map(|value| value.to_string()).collect(),
            identity: MessageIdentity {
                account_id: 1,
                folder_id: 1,
                message_id: 1,
                server_id: "1:x".to_string(),
            },
            folder_server_id: "1".to_string(),
            original: dummy_message(),
        }
    }

    // ---------------- 纯函数：主题 / References / 引用格式 ----------------

    #[test]
    fn reply_subject_is_idempotent_after_leading_whitespace_and_case_insensitive() {
        assert_eq!(reply_subject(None), "Re:");
        assert_eq!(reply_subject(Some("")), "Re:");
        assert_eq!(reply_subject(Some("Hello")), "Re: Hello");
        assert_eq!(reply_subject(Some("Re: Hello")), "Re: Hello");
        assert_eq!(reply_subject(Some("RE: Hello")), "RE: Hello");
        assert_eq!(reply_subject(Some("  re: Hello")), "  re: Hello");
        assert_eq!(reply_subject(Some("  Hello")), "Re:   Hello");
        assert_eq!(reply_subject(Some("Response")), "Re: Response");
        assert_eq!(reply_subject(Some("re")), "Re: re");
        // 非 ASCII 主题不能按字节安全切分导致 panic。
        assert_eq!(reply_subject(Some("😀")), "Re: 😀");
        assert_eq!(reply_subject(Some("éé")), "Re: éé");
        assert_eq!(reply_subject(Some("  re: 😀")), "  re: 😀");
        assert_eq!(reply_subject(Some("Ré: x")), "Re: Ré: x");
    }

    #[test]
    fn references_algorithm_prefers_original_references_and_dedupes_in_order() {
        let r1 = "<r1@example.com>".to_string();
        let r2 = "<r2@example.com>".to_string();
        let orig = "<orig@example.com>".to_string();
        let ir = "<inreply@example.com>".to_string();
        assert_eq!(
            build_reply_references(&[r1.clone(), r2.clone()], Some(&ir), Some(&orig)),
            vec![r1.clone(), r2.clone(), orig.clone()]
        );
        // 原 References 非空时不插入原 In-Reply-To。
        assert_eq!(
            build_reply_references(std::slice::from_ref(&r1), Some(&ir), Some(&orig)),
            vec![r1.clone(), orig.clone()]
        );
        // References 已含原 Message-ID / 重复项：去重保序。
        assert_eq!(
            build_reply_references(
                &[r1.clone(), orig.clone(), r2.clone(), r1.clone()],
                Some(&ir),
                Some(&orig)
            ),
            vec![r1.clone(), orig.clone(), r2.clone()]
        );
        // 空 References 时用 In-Reply-To 作基链。
        assert_eq!(
            build_reply_references(&[], Some(&ir), Some(&orig)),
            vec![ir.clone(), orig.clone()]
        );
        // In-Reply-To 等于原 Message-ID 时不重复。
        assert_eq!(
            build_reply_references(&[], Some(&orig), Some(&orig)),
            vec![orig.clone()]
        );
        // 两者都空时只含原 Message-ID；原 Message-ID 缺失时可为空。
        assert_eq!(
            build_reply_references(&[], None, Some(&orig)),
            vec![orig.clone()]
        );
        assert!(build_reply_references(&[], Some(&ir), None) == vec![ir]);
        assert!(build_reply_references(&[], None, None).is_empty());
    }

    #[test]
    fn compose_plain_quote_exact_format_and_normalization() {
        let source = "line1\r\n\r\nline3\rline4\r\n\r\n";
        let quote = build_quote_block(
            source,
            false,
            Some("2026-12-20T10:00:00Z"),
            Some("Alice <alice@example.com>"),
        );
        assert_eq!(
            quote,
            "On 2026-12-20T10:00:00Z, Alice <alice@example.com> wrote:\n> line1\n>\n> line3\n> line4"
        );
        assert_eq!(
            compose_reply_body(
                Some("Hi\r\nthere"),
                Some(source),
                false,
                false,
                Some("2026-12-20T10:00:00Z"),
                Some("Alice <alice@example.com>"),
            ),
            "Hi\nthere\n\nOn 2026-12-20T10:00:00Z, Alice <alice@example.com> wrote:\n> line1\n>\n> line3\n> line4"
        );
        // 空用户正文只输出 quote；无引用只输出用户正文。
        assert_eq!(
            compose_reply_body(Some(""), Some("x"), false, false, None, None),
            "On (unknown date), (unknown sender) wrote:\n> x"
        );
        assert_eq!(
            compose_reply_body(None, Some("x"), false, false, None, None),
            "On (unknown date), (unknown sender) wrote:\n> x"
        );
        assert_eq!(
            compose_reply_body(Some("only"), Some("x"), false, true, None, None),
            "only"
        );
        assert_eq!(
            compose_reply_body(None, Some("x"), false, true, None, None),
            ""
        );
        // 仅空白的 quote_source 视为无引用；尾部空行全部移除。
        assert_eq!(
            compose_reply_body(None, Some(" \n\n"), false, false, None, None),
            ""
        );
        assert_eq!(
            build_quote_block("a\n\n\n", false, None, None),
            "On (unknown date), (unknown sender) wrote:\n> a"
        );
        // 尾部仅含空格/制表符的空白行同样清理，不留下 `>    `。
        assert_eq!(
            build_quote_block("a\n   \n\t\n", false, None, None),
            "On (unknown date), (unknown sender) wrote:\n> a"
        );
    }

    #[test]
    fn compose_html_quote_exact_format_escaping_and_no_trailing_br() {
        let quote = build_quote_block(
            "a & b\r\n<b>\"x\"</b>\r\n\r\nlast'",
            true,
            Some("2026-01-01 <date>"),
            Some("A&B <a@example.com>"),
        );
        assert_eq!(
            quote,
            "<p>On 2026-01-01 &lt;date&gt;, A&amp;B &lt;a@example.com&gt; wrote:</p><blockquote>a &amp; b<br>&lt;b&gt;&quot;x&quot;&lt;/b&gt;<br><br>last&#39;</blockquote>"
        );
        assert_eq!(
            compose_reply_body(
                Some("<p>Hi</p>\r\n"),
                Some("line1\nline2\n\n"),
                true,
                false,
                Some("d"),
                Some("f")
            ),
            "<p>Hi</p>\n<br><br><p>On d, f wrote:</p><blockquote>line1<br>line2</blockquote>"
        );
        assert_eq!(
            compose_reply_body(None, Some("line"), true, false, None, None),
            "<p>On (unknown date), (unknown sender) wrote:</p><blockquote>line</blockquote>"
        );
        assert_eq!(
            compose_reply_body(Some("<b>x</b>"), Some("line"), true, true, None, None),
            "<b>x</b>"
        );
        assert_eq!(
            compose_reply_body(None, Some("line"), true, true, None, None),
            ""
        );
        // quote_source 尾部空行清理后不产生尾部 <br>。
        assert!(!build_quote_block("line\n\n", true, None, None).contains("<br></blockquote>"));
        // 尾部仅含空格/制表符的空白行同样清理，不留下 `<br>   `。
        assert_eq!(
            build_quote_block("line\n   \n\t\n", true, None, None),
            "<p>On (unknown date), (unknown sender) wrote:</p><blockquote>line</blockquote>"
        );
    }

    #[test]
    fn merge_warnings_and_parse_ids_and_single_address() {
        assert_eq!(
            merge_warnings(["a", "b", "a", "", "c"]),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert_eq!(
            combine_warnings(&[
                vec!["a".to_string()],
                vec!["b".to_string(), "a".to_string()]
            ]),
            vec!["a".to_string(), "b".to_string()]
        );
        for valid in ["1", " 42 ", "0007"] {
            assert_eq!(
                parse_local_message_id(valid).unwrap(),
                valid.trim().parse::<i64>().unwrap()
            );
        }
        for invalid in [
            "",
            "0",
            "-1",
            "+1",
            "1:abc",
            "abc",
            "1.5",
            "999999999999999999999999",
        ] {
            let err = parse_local_message_id(invalid).unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{invalid}: {err:?}");
        }

        assert_eq!(
            extract_single_address(Some("Alice <Alice@Example.com>")),
            Some("Alice@Example.com".to_string())
        );
        assert_eq!(
            extract_single_address(Some("bare@Example.com")),
            Some("bare@Example.com".to_string())
        );
        assert_eq!(extract_single_address(None), None);
        assert_eq!(extract_single_address(Some("  ")), None);
        assert_eq!(
            extract_single_address(Some("a@example.com, b@example.com")),
            None
        );
        assert_eq!(extract_single_address(Some("bad@, a@example.com")), None);
        assert_eq!(extract_single_address(Some("bad@")), None);
    }

    // ---------------- 收件人推导 ----------------

    #[test]
    fn single_reply_uses_reply_to_then_from_and_excludes_self() {
        let ctx = recipients_context(
            Some("Reply@Example.com"),
            Some("From@Example.com"),
            &["other@example.com"],
            &["cc@example.com"],
        );
        let out =
            derive_recipients(&ctx, "alice@example.com", false, None, None, false, false).unwrap();
        assert_eq!(out.to, vec!["Reply@Example.com".to_string()]);
        assert!(out.cc.is_empty());

        let ctx = recipients_context(None, Some("From@Example.com"), &[], &["cc@example.com"]);
        let out =
            derive_recipients(&ctx, "alice@example.com", false, None, None, false, false).unwrap();
        assert_eq!(out.to, vec!["From@Example.com".to_string()]);
        assert!(out.cc.is_empty(), "cc exception only applies to fallback");

        // 主地址是自身 → 回退原 To（解析、排除自身、大小写不敏感去重）。
        let ctx = recipients_context(
            Some("ALICE@example.com"),
            Some("x@example.com"),
            &[
                "Alice <alice@example.com>",
                "Bob <Bob@Example.com>",
                "bob@example.com, Carol <carol@example.com>",
            ],
            &["cc@example.com"],
        );
        let out =
            derive_recipients(&ctx, "Alice@Example.com", false, None, None, false, false).unwrap();
        assert_eq!(
            out.to,
            vec![
                "Bob@Example.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert!(out.cc.is_empty(), "fallback To non-empty → Cc stays empty");
    }

    #[test]
    fn recipient_derivation_revalidates_reply_to_and_from() {
        // 非法/多地址 Reply-To 回退到合法 From（单回复与 Reply-All 均如此）。
        for reply_to in [
            "bad@",
            "a@example.com, b@example.com",
            "bad@, a@example.com",
        ] {
            let ctx = recipients_context(
                Some(reply_to),
                Some("From <From@Example.com>"),
                &["orig@example.com"],
                &[],
            );
            let out = derive_recipients(&ctx, "alice@example.com", false, None, None, false, false)
                .unwrap();
            assert_eq!(out.to, vec!["From@Example.com".to_string()], "{reply_to}");
            let out = derive_recipients(&ctx, "alice@example.com", true, None, None, false, false)
                .unwrap();
            assert_eq!(
                out.to,
                vec![
                    "From@Example.com".to_string(),
                    "orig@example.com".to_string()
                ],
                "{reply_to}"
            );
        }

        // 合法但带显示名的 Reply-To 归一为裸地址并优先于 From。
        let ctx = recipients_context(
            Some(" Reply <Reply@Example.com> "),
            Some("From@Example.com"),
            &["orig@example.com"],
            &[],
        );
        let out =
            derive_recipients(&ctx, "alice@example.com", false, None, None, false, false).unwrap();
        assert_eq!(out.to, vec!["Reply@Example.com".to_string()]);

        // Reply-To 与 From 均无效时回退原 To。
        let ctx = recipients_context(Some("bad@"), Some("also bad@"), &["orig@example.com"], &[]);
        let out =
            derive_recipients(&ctx, "alice@example.com", false, None, None, false, false).unwrap();
        assert_eq!(out.to, vec!["orig@example.com".to_string()]);
    }

    #[test]
    fn single_reply_cc_exception_and_invalid_auto_items_warn() {
        // 进入 To 回退分支且回退后 To 仍空 → Cc 用原 Cc（排除自身、去重）。
        let ctx = recipients_context(
            Some("alice@example.com"),
            Some("x@example.com"),
            &["bad@", "alice@example.com"],
            &[
                "cc1@example.com",
                "CC1@example.com",
                "alice@example.com",
                "bad2@",
                "cc2@example.com",
            ],
        );
        let out =
            derive_recipients(&ctx, "alice@example.com", false, None, None, false, false).unwrap();
        assert!(out.to.is_empty());
        assert_eq!(
            out.cc,
            vec!["cc1@example.com".to_string(), "cc2@example.com".to_string()]
        );
        assert_eq!(out.warnings.len(), 2, "{out:?}");
        assert!(out
            .warnings
            .iter()
            .all(|w| w.contains("invalid address item")));

        // 无主地址时也进入回退分支。
        let ctx = recipients_context(None, None, &[], &["cc@example.com"]);
        let out =
            derive_recipients(&ctx, "alice@example.com", false, None, None, false, false).unwrap();
        assert!(out.to.is_empty());
        assert_eq!(out.cc, vec!["cc@example.com".to_string()]);
    }

    #[test]
    fn reply_all_merges_dedupes_excludes_self_and_removes_cc_from_to() {
        let ctx = recipients_context(
            Some("Reply@Example.com"),
            Some("From@Example.com"),
            &[
                "alice@example.com",
                "bob@EXAMPLE.com",
                "Bob <bob@example.com>",
                "carol@example.com",
                "bad@",
            ],
            &[
                "carol@example.com",
                "dave@example.com",
                "DAVE@example.com",
                "alice@example.com",
                "reply@example.com",
                "badcc@",
            ],
        );
        let out =
            derive_recipients(&ctx, "alice@example.com", true, None, None, false, false).unwrap();
        assert_eq!(
            out.to,
            vec![
                "Reply@Example.com".to_string(),
                "bob@EXAMPLE.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert_eq!(
            out.cc,
            vec!["dave@example.com".to_string()],
            "Cc removes addresses already in To, case-insensitively"
        );
        assert_eq!(out.warnings.len(), 2, "{out:?}");

        // To 空但 Cc 非空允许。
        let ctx = recipients_context(
            Some("alice@example.com"),
            None,
            &["alice@example.com"],
            &["cc@example.com"],
        );
        let out =
            derive_recipients(&ctx, "alice@example.com", true, None, None, false, false).unwrap();
        assert!(out.to.is_empty());
        assert_eq!(out.cc, vec!["cc@example.com".to_string()]);
    }

    #[test]
    fn explicit_overrides_and_empty_recipient_rules() {
        let ctx = recipients_context(
            Some("primary@example.com"),
            None,
            &["orig@example.com"],
            &["origcc@example.com"],
        );
        // 显式覆盖不排除自身 / 不去重。
        let out = derive_recipients(
            &ctx,
            "alice@example.com",
            false,
            Some(vec![
                "Alice@Example.com".to_string(),
                "A@Example.com".to_string(),
                "a@example.com".to_string(),
            ]),
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(
            out.to,
            vec![
                "Alice@Example.com".to_string(),
                "A@Example.com".to_string(),
                "a@example.com".to_string()
            ]
        );

        // --all 时未显式的一侧仍自动推导。
        let ctx_all = recipients_context(
            Some("primary@example.com"),
            None,
            &["orig@example.com"],
            &["origcc@example.com"],
        );
        let out = derive_recipients(
            &ctx_all,
            "alice@example.com",
            true,
            Some(vec!["explicit@example.com".to_string()]),
            None,
            false,
            false,
        )
        .unwrap();
        assert_eq!(out.to, vec!["explicit@example.com".to_string()]);
        assert_eq!(out.cc, vec!["origcc@example.com".to_string()]);

        // 显式空覆盖非空自动结果：send 拒绝；draft new 允许。
        let ctx = recipients_context(Some("primary@example.com"), None, &[], &[]);
        let err = derive_recipients(
            &ctx,
            "alice@example.com",
            false,
            Some(Vec::new()),
            None,
            false,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        let out = derive_recipients(
            &ctx,
            "alice@example.com",
            false,
            Some(Vec::new()),
            None,
            true,
            false,
        )
        .unwrap();
        assert!(out.to.is_empty() && out.cc.is_empty());

        // 自动推导为空：无论 allow_empty_after_explicit 均拒绝（含显式空）。
        let empty_ctx = recipients_context(
            None,
            None,
            &["bad@", "alice@example.com"],
            &["alice@example.com"],
        );
        for allow in [false, true] {
            let err = derive_recipients(
                &empty_ctx,
                "alice@example.com",
                false,
                None,
                None,
                allow,
                false,
            )
            .unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
            let err = derive_recipients(
                &empty_ctx,
                "alice@example.com",
                false,
                Some(Vec::new()),
                None,
                allow,
                false,
            )
            .unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        }
        // 自动为空但显式给出非空地址：允许（显式覆盖）。
        let out = derive_recipients(
            &empty_ctx,
            "alice@example.com",
            false,
            Some(vec!["override@example.com".to_string()]),
            None,
            true,
            false,
        )
        .unwrap();
        assert_eq!(out.to, vec!["override@example.com".to_string()]);
        // 自动全空（all 模式）同样拒绝。
        let err = derive_recipients(
            &empty_ctx,
            "alice@example.com",
            true,
            None,
            None,
            true,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    }

    #[test]
    fn bcc_allows_empty_to_cc_and_error_text_mentions_bcc() {
        // 自动推导为空 + has_bcc：允许（单回复与 Reply-All）。
        let empty_ctx = recipients_context(
            None,
            None,
            &["bad@", "alice@example.com"],
            &["alice@example.com"],
        );
        for all in [false, true] {
            let err = derive_recipients(
                &empty_ctx,
                "alice@example.com",
                all,
                None,
                None,
                false,
                false,
            )
            .unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
            assert_eq!(err.exit_code(), 1);
            let text = err.to_string();
            assert!(text.contains("no recipients could be derived"), "{text}");
            assert!(text.contains("--to/--cc/--bcc"), "{text}");

            let out = derive_recipients(
                &empty_ctx,
                "alice@example.com",
                all,
                None,
                None,
                false,
                true,
            )
            .unwrap();
            assert!(out.to.is_empty() && out.cc.is_empty());
        }

        // 显式清空自动推导结果：无 bcc 仍拒绝（含 draft new 允许清空路径）；
        // 有合法 bcc 允许。错误文案包含 --bcc。
        let ctx = recipients_context(
            Some("primary@example.com"),
            None,
            &["orig@example.com"],
            &[],
        );
        let err = derive_recipients(
            &ctx,
            "alice@example.com",
            false,
            Some(Vec::new()),
            Some(Vec::new()),
            false,
            false,
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 1);
        let text = err.to_string();
        assert!(
            text.contains("message has no recipients (To/Cc/Bcc); pass --to/--cc/--bcc"),
            "{text}"
        );
        let out = derive_recipients(
            &ctx,
            "alice@example.com",
            false,
            Some(Vec::new()),
            Some(Vec::new()),
            false,
            true,
        )
        .unwrap();
        assert!(out.to.is_empty() && out.cc.is_empty());

        // draft new --reply-to 无 bcc：显式清空非空自动结果仍允许。
        let out = derive_recipients(
            &ctx,
            "alice@example.com",
            false,
            Some(Vec::new()),
            Some(Vec::new()),
            true,
            false,
        )
        .unwrap();
        assert!(out.to.is_empty() && out.cc.is_empty());
    }

    // ---------------- 回复上下文 / 缓存 / dry-run ----------------

    #[test]
    fn build_context_cache_hit_avoids_network_and_uses_cached_headers() {
        let (_db, store, account_id, folder) = setup("ctx_hit");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("Hello"),
            Some("Alice <alice@example.com>"),
            &["bob@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            Some("2026-12-20T10:00:00Z"),
            None,
        );
        cache_threading(
            &store,
            account_id,
            id,
            "<orig@example.com>",
            Some("<parent@example.com>"),
            Some("<r1@example.com> <parent@example.com>"),
            Some("Reply@Example.com"),
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new();
        let ctx = build_context(&store, &transport, account_id, &message, false).unwrap();
        assert!(transport.post_calls().is_empty());
        assert!(transport.limited_calls().is_empty());
        assert_eq!(
            ctx.original_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(ctx.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            ctx.references,
            vec![
                "<r1@example.com>".to_string(),
                "<parent@example.com>".to_string(),
                "<orig@example.com>".to_string()
            ]
        );
        assert!(!ctx.threading_unavailable);
        assert!(ctx.warnings.is_empty());
        assert_eq!(ctx.resolved_from.as_deref(), Some("alice@example.com"));
        assert_eq!(ctx.reply_to_addr.as_deref(), Some("Reply@Example.com"));
    }

    #[test]
    fn recipient_derivation_falls_back_to_from_for_corrupt_cached_reply_to() {
        let (_db, store, account_id, folder) = setup("derive_bad_reply_to");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("Hello"),
            Some("Sender <Sender@Example.com>"),
            &["alice@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            Some("2026-12-20T10:00:00Z"),
            None,
        );
        cache_threading(
            &store,
            account_id,
            id,
            "<orig@example.com>",
            None,
            None,
            Some("bad@, Reply@Example.com"),
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new();
        for dry_run in [true, false] {
            let ctx = build_context(&store, &transport, account_id, &message, dry_run).unwrap();
            assert_eq!(
                ctx.reply_to_addr.as_deref(),
                Some("bad@, Reply@Example.com"),
                "dry_run={dry_run}"
            );
            assert_eq!(ctx.resolved_from.as_deref(), Some("Sender@Example.com"));
            let out = derive_recipients(&ctx, "alice@example.com", false, None, None, false, false)
                .unwrap();
            assert_eq!(out.to, vec!["Sender@Example.com".to_string()]);
            assert!(out.cc.is_empty(), "dry_run={dry_run}");
        }
        assert!(transport.post_calls().is_empty());
        assert!(transport.limited_calls().is_empty());
    }

    #[test]
    fn build_context_miss_fetches_mime_limited_and_caches_four_columns() {
        let (_db, store, account_id, folder) = setup("ctx_miss");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("Hello"),
            Some("Local Alice <Local@Example.com>"),
            &["bob@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            Some("2026-12-20T10:00:00Z"),
            None,
        );
        let mime = concat!(
            "From: Mime Alice <mime@example.com>\r\n",
            "To: bob@example.com\r\n",
            "Message-ID: <orig@example.com>\r\n",
            "In-Reply-To: <parent@example.com>\r\n",
            "References: <r1@example.com> <parent@example.com>\r\n",
            "Reply-To: Reply@Example.com\r\n",
            "\r\n",
            "body"
        );
        let transport = MockTransport::new().with_limited(MockReply::Ok(mime_response(mime)));
        let message = store.get_message(id).unwrap().unwrap();
        let ctx = build_context(&store, &transport, account_id, &message, false).unwrap();
        let limited = transport.limited_calls();
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].0, "ItemOperations");
        assert!(limited[0].2, "MIME Fetch is idempotent");
        assert_eq!(limited[0].3, transport::MAX_MIME_FETCH_RESPONSE_BYTES);
        assert_eq!(
            limited[0].1,
            item_ops::build_fetch_mime_request("1", "1:orig").unwrap()
        );
        assert!(transport.post_calls().is_empty());

        assert_eq!(
            ctx.original_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(ctx.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            ctx.references,
            vec![
                "<r1@example.com>".to_string(),
                "<parent@example.com>".to_string(),
                "<orig@example.com>".to_string()
            ]
        );
        assert_eq!(ctx.resolved_from.as_deref(), Some("Local@Example.com"));
        assert_eq!(ctx.reply_to_addr.as_deref(), Some("Reply@Example.com"));
        assert!(!ctx.threading_unavailable);
        assert!(ctx.warnings.is_empty());

        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(
            stored.internet_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(stored.in_reply_to.as_deref(), Some("<parent@example.com>"));
        assert_eq!(
            stored.references_header.as_deref(),
            Some("<r1@example.com> <parent@example.com>")
        );
        assert_eq!(stored.reply_to_addr.as_deref(), Some("Reply@Example.com"));
        // MIME From 不写入 schema，原 from_addr 保持不变。
        assert_eq!(
            stored.from_addr.as_deref(),
            Some("Local Alice <Local@Example.com>")
        );
    }

    #[test]
    fn build_context_invalid_local_from_forces_mime_fetch_even_when_cached() {
        for (name, cached_id, from_addr) in [
            (
                "ctx_invalid_from_cached",
                Some("<old@example.com>"),
                Some("broken address"),
            ),
            ("ctx_missing_from", None, None),
        ] {
            let (_db, store, account_id, folder) = setup(name);
            let id = insert_message(
                &store,
                folder.id,
                "1:orig",
                Some("Hello"),
                from_addr,
                &["bob@example.com"],
                &[],
                Some("body"),
                BODY_STATE_FULL,
                Some("2026-12-20T10:00:00Z"),
                None,
            );
            if let Some(cached) = cached_id {
                cache_threading(
                    &store,
                    account_id,
                    id,
                    cached,
                    Some("<old-ir@example.com>"),
                    Some("<old-r@example.com>"),
                    Some("oldreply@example.com"),
                );
            }
            let mime = concat!(
                "From: \"Doe, John\" <John.Doe@Example.com>\r\n",
                "Message-ID: <new@example.com>\r\n",
                "In-Reply-To: <new-parent@example.com>\r\n",
                "References: <new-r@example.com>\r\n",
                "Reply-To: NewReply@Example.com\r\n",
                "\r\n",
                "secret-body"
            );
            let transport = MockTransport::new().with_limited(MockReply::Ok(mime_response(mime)));
            let message = store.get_message(id).unwrap().unwrap();
            let ctx = build_context(&store, &transport, account_id, &message, false).unwrap();
            assert_eq!(transport.limited_calls().len(), 1, "{name}");
            assert_eq!(ctx.resolved_from.as_deref(), Some("John.Doe@Example.com"));
            assert_eq!(
                ctx.original_message_id.as_deref(),
                Some("<new@example.com>")
            );
            assert_eq!(ctx.reply_to_addr.as_deref(), Some("NewReply@Example.com"));
            let stored = store.get_message(id).unwrap().unwrap();
            assert_eq!(
                stored.internet_message_id.as_deref(),
                Some("<new@example.com>")
            );
            assert_eq!(
                stored.in_reply_to.as_deref(),
                Some("<new-parent@example.com>")
            );
            assert_eq!(
                stored.references_header.as_deref(),
                Some("<new-r@example.com>")
            );
            assert_eq!(
                stored.reply_to_addr.as_deref(),
                Some("NewReply@Example.com")
            );
            assert_eq!(stored.from_addr.as_deref(), from_addr);
        }
    }

    #[test]
    fn build_context_fetch_errors_propagate_without_cache_change_or_content_leak() {
        let (_db, store, account_id, folder) = setup("ctx_fetch_err");
        let sentinel = "SENTINEL_MIME_HEADER_VALUE";
        let bad_mime = format!("Subject: {sentinel}\r\n\r\nbody");
        let cases: Vec<(String, MockReply, i32)> = vec![
            (
                "1:bad-mime".to_string(),
                MockReply::Ok(mime_response(&bad_mime)),
                5,
            ),
            (
                "1:auth".to_string(),
                MockReply::Err(Error::Auth("denied".to_string())),
                3,
            ),
            (
                "1:network".to_string(),
                MockReply::Err(Error::Network("down".to_string())),
                4,
            ),
            (
                "1:protocol".to_string(),
                MockReply::Err(Error::Protocol("bad status".to_string())),
                5,
            ),
        ];
        for (index, (server_id, reply, expected_code)) in cases.into_iter().enumerate() {
            let id = insert_message(
                &store,
                folder.id,
                &server_id,
                Some("Hello"),
                Some("alice@example.com"),
                &["bob@example.com"],
                &[],
                Some("body"),
                BODY_STATE_FULL,
                Some("2026-12-20T10:00:00Z"),
                None,
            );
            let transport = MockTransport::new().with_limited(reply);
            let message = store.get_message(id).unwrap().unwrap();
            let err = build_context(&store, &transport, account_id, &message, false)
                .expect_err("must fail");
            assert_eq!(err.exit_code(), expected_code, "case {index}: {err:?}");
            assert!(!err.to_string().contains(sentinel), "{err}");
            assert_eq!(transport.limited_calls().len(), 1, "case {index}");
            let stored = store.get_message(id).unwrap().unwrap();
            assert_eq!(stored.internet_message_id, None, "case {index}");
            assert_eq!(stored.in_reply_to, None);
            assert_eq!(stored.references_header, None);
            assert_eq!(stored.reply_to_addr, None);
        }
    }

    #[test]
    fn build_context_dry_run_never_uses_transport_or_writes_cache() {
        let (_db, store, account_id, folder) = setup("ctx_dry");
        // 无缓存：threading_unavailable=true + warning；可用本地 body，但上下文不取正文。
        let id = insert_message(
            &store,
            folder.id,
            "1:nocache",
            Some("Hello"),
            Some("Alice <alice@example.com>"),
            &["bob@example.com"],
            &[],
            Some("local body"),
            BODY_STATE_PARTIAL,
            Some("2026-12-20T10:00:00Z"),
            None,
        );
        let transport = MockTransport::new();
        let message = store.get_message(id).unwrap().unwrap();
        let ctx = build_context(&store, &transport, account_id, &message, true).unwrap();
        assert!(transport.post_calls().is_empty());
        assert!(transport.limited_calls().is_empty());
        assert!(ctx.threading_unavailable);
        assert_eq!(ctx.warnings, vec![threading_unavailable_warning(id)]);
        assert_eq!(ctx.original_message_id, None);
        assert_eq!(ctx.in_reply_to, None);
        assert!(ctx.references.is_empty());
        assert_eq!(ctx.resolved_from.as_deref(), Some("alice@example.com"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.internet_message_id, None);
        assert_eq!(stored.in_reply_to, None);
        assert_eq!(stored.references_header, None);
        assert_eq!(stored.reply_to_addr, None);

        // 已缓存但本地 From 无效：threading_unavailable=false + MIME From warning。
        let id = insert_message(
            &store,
            folder.id,
            "1:badfrom",
            Some("Hello"),
            Some("not an address"),
            &["bob@example.com"],
            &[],
            Some("local body"),
            BODY_STATE_FULL,
            None,
            None,
        );
        cache_threading(
            &store,
            account_id,
            id,
            "<orig@example.com>",
            Some("<parent@example.com>"),
            Some("<r1@example.com>"),
            Some("Reply@Example.com"),
        );
        let message = store.get_message(id).unwrap().unwrap();
        let ctx = build_context(&store, &transport, account_id, &message, true).unwrap();
        assert!(transport.post_calls().is_empty());
        assert!(transport.limited_calls().is_empty());
        assert!(!ctx.threading_unavailable);
        assert_eq!(ctx.warnings, vec![mime_from_unavailable_warning(id)]);
        assert_eq!(
            ctx.original_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(ctx.in_reply_to.as_deref(), Some("<orig@example.com>"));
        assert_eq!(
            ctx.references,
            vec![
                "<r1@example.com>".to_string(),
                "<orig@example.com>".to_string()
            ]
        );
        assert_eq!(ctx.resolved_from, None);
        assert_eq!(ctx.reply_to_addr.as_deref(), Some("Reply@Example.com"));
        // dry-run 不写缓存。
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(
            stored.internet_message_id.as_deref(),
            Some("<orig@example.com>")
        );
        assert_eq!(stored.from_addr.as_deref(), Some("not an address"));

        // 缓存齐全且本地 From 合法：无 warning。
        let id = insert_message(
            &store,
            folder.id,
            "1:fullcache",
            Some("Hello"),
            Some("Alice <alice@example.com>"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        cache_threading(
            &store,
            account_id,
            id,
            "<orig2@example.com>",
            None,
            None,
            None,
        );
        let message = store.get_message(id).unwrap().unwrap();
        let ctx = build_context(&store, &transport, account_id, &message, true).unwrap();
        assert!(!ctx.threading_unavailable);
        assert!(ctx.warnings.is_empty());
        assert_eq!(ctx.in_reply_to.as_deref(), Some("<orig2@example.com>"));
        assert_eq!(ctx.references, vec!["<orig2@example.com>".to_string()]);
    }

    #[test]
    fn build_context_identity_check_fails_when_message_disappears_during_fetch() {
        let (_db, store, account_id, folder) = setup("ctx_identity");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("Hello"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            None,
            None,
        );
        struct DeletingTransport<'a> {
            store: &'a Store,
            folder_id: i64,
            server_id: &'a str,
            mime: Vec<u8>,
        }
        impl CommandTransport for DeletingTransport<'_> {
            fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
                Err(Error::Config("unexpected post".to_string()))
            }
            fn post_limited(
                &self,
                _cmd: &str,
                _body: &[u8],
                _idempotent: bool,
                _max_response_bytes: usize,
            ) -> Result<Vec<u8>> {
                self.store.delete_message(self.folder_id, self.server_id)?;
                Ok(self.mime.clone())
            }
        }
        let mime = mime_response("Message-ID: <orig@example.com>\r\n\r\nbody");
        let transport = DeletingTransport {
            store: &store,
            folder_id: folder.id,
            server_id: "1:orig",
            mime,
        };
        let message = store.get_message(id).unwrap().unwrap();
        let err = build_context(&store, &transport, account_id, &message, false).unwrap_err();
        assert!(
            err.to_string().contains("no longer exists") || err.to_string().contains("changed"),
            "{err}"
        );
    }

    #[test]
    fn build_context_dry_run_without_message_id_ignores_stale_threading_columns() {
        let (db, store, account_id, folder) = setup("ctx_dry_stale");
        let id = insert_message(
            &store,
            folder.id,
            "1:stale",
            Some("Hello"),
            Some("Alice <alice@example.com>"),
            &["bob@example.com"],
            &[],
            Some("local body"),
            BODY_STATE_PARTIAL,
            None,
            None,
        );
        let conn = rusqlite::Connection::open(&db.path).unwrap();
        conn.execute(
            "UPDATE message SET in_reply_to = ?1, references_header = ?2, reply_to_addr = ?3 \
             WHERE id = ?4",
            rusqlite::params![
                "<stale-parent@example.com>",
                "<stale-ref@example.com>",
                "Stale <stale@example.com>",
                id,
            ],
        )
        .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        assert_eq!(message.internet_message_id, None);
        assert!(message.in_reply_to.is_some());
        assert!(message.references_header.is_some());
        assert!(message.reply_to_addr.is_some());

        let transport = MockTransport::new();
        let ctx = build_context(&store, &transport, account_id, &message, true).unwrap();
        assert!(transport.post_calls().is_empty());
        assert!(transport.limited_calls().is_empty());
        assert!(ctx.threading_unavailable);
        assert_eq!(ctx.original_message_id, None);
        assert_eq!(ctx.in_reply_to, None);
        assert!(ctx.references.is_empty());
        assert_eq!(ctx.reply_to_addr, None);
        // dry-run 不改写残留列。
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(
            stored.in_reply_to.as_deref(),
            Some("<stale-parent@example.com>")
        );
        assert_eq!(
            stored.references_header.as_deref(),
            Some("<stale-ref@example.com>")
        );
        assert_eq!(
            stored.reply_to_addr.as_deref(),
            Some("Stale <stale@example.com>")
        );
    }

    // ---------------- strict 正文 Fetch / 引用正文 ----------------

    #[test]
    fn quote_body_dry_run_and_local_full_shortcut_never_fetch() {
        let (_db, store, account_id, folder) = setup("quote_local");
        let id = insert_message(
            &store,
            folder.id,
            "1:full",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            Some("Local full body\r\nline2"),
            BODY_STATE_FULL,
            None,
            None,
        );
        let ctx = context_for(&store, account_id, id);
        let transport = MockTransport::new();
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body.as_deref(), Some("Local full body\r\nline2"));
        assert!(out.warnings.is_empty());
        assert!(transport.post_calls().is_empty());

        let out = fetch_quote_body(&store, &transport, &ctx, true).unwrap();
        assert_eq!(out.body.as_deref(), Some("Local full body\r\nline2"));
        assert!(out.warnings.is_empty());
        assert!(transport.post_calls().is_empty());

        // dry-run 可用 partial 本地文本；本地无文本时省略 + warning 且不 Fetch。
        let id = insert_message(
            &store,
            folder.id,
            "1:partial",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            Some("Partial local text"),
            BODY_STATE_PARTIAL,
            None,
            None,
        );
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, true).unwrap();
        assert_eq!(out.body.as_deref(), Some("Partial local text"));
        assert!(out.warnings.is_empty());

        let id = insert_message(
            &store,
            folder.id,
            "1:missing",
            Some("S"),
            None,
            &[],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, true).unwrap();
        assert_eq!(out.body, None);
        assert_eq!(out.warnings.len(), 1);
        assert!(
            out.warnings[0].contains("dry-run will not fetch"),
            "{out:?}"
        );
        assert!(transport.post_calls().is_empty());
    }

    #[test]
    fn quote_body_for_reply_skips_fetch_and_warnings_when_no_quote() {
        let (_db, store, account_id, folder) = setup("quote_no_quote");
        let id = insert_message(
            &store,
            folder.id,
            "1:need_fetch",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let ctx = context_for(&store, account_id, id);
        let transport = MockTransport::new().with_posts(vec![MockReply::Err(Error::Protocol(
            "MUST NOT FETCH BODY".to_string(),
        ))]);
        let out = quote_body_for_reply(&store, &transport, &ctx, false, true).unwrap();
        assert_eq!(out, QuoteBodyOutcome::default());
        assert!(out.body.is_none());
        assert!(out.warnings.is_empty());
        assert!(transport.post_calls().is_empty());
        assert!(transport.limited_calls().is_empty());

        // dry-run 即使本地无正文也不产生 quote warning、不 Fetch。
        let out = quote_body_for_reply(&store, &transport, &ctx, true, true).unwrap();
        assert_eq!(out, QuoteBodyOutcome::default());
        assert!(transport.post_calls().is_empty());
        assert!(transport.limited_calls().is_empty());
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text, None);
        assert_eq!(stored.body_state, BODY_STATE_MISSING);
    }

    #[test]
    fn quote_body_strict_fetch_type1_caches_and_handles_truncation() {
        let (_db, store, account_id, folder) = setup("quote_t1");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            Some("partial local"),
            BODY_STATE_PARTIAL,
            None,
            None,
        );
        // 非 dry-run + body_state=partial 不走本地捷径；Fetch Type=1 完整正文。
        let transport = MockTransport::new().with_post(MockReply::Ok(text_response(
            "1",
            Some("1"),
            Some("1"),
            None,
            Some("Fetched plain"),
        )));
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body.as_deref(), Some("Fetched plain"));
        assert!(out.warnings.is_empty());
        let calls = transport.post_calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "ItemOperations");
        assert!(calls[0].2);
        assert_eq!(
            calls[0].1,
            item_ops::build_fetch_body_request_default("1", "1:orig").unwrap()
        );
        assert!(transport.limited_calls().is_empty());
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("Fetched plain"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);

        // Truncated=1 且有文本：仍引用文本，但缓存为 partial 并给 warning。
        let id = insert_message(
            &store,
            folder.id,
            "1:trunc",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let transport = MockTransport::new().with_post(MockReply::Ok(text_response(
            "1",
            None,
            Some("1"),
            Some("1"),
            Some("Truncated text"),
        )));
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body.as_deref(), Some("Truncated text"));
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("truncated"), "{out:?}");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("Truncated text"));
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);

        // `<Truncated/>` 空元素按 true 处理：仍走 partial 正文 + warning 分支。
        let id = insert_message(
            &store,
            folder.id,
            "1:trunc_empty_elem",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let transport =
            MockTransport::new().with_post(MockReply::Ok(body_response_with_truncated_node(
                "1",
                None,
                Some("1"),
                Some(WbxmlNode::new(PAGE_ASB, "Truncated")),
                Some(WbxmlNode::text(
                    PAGE_ASB,
                    "Data",
                    "Empty-element truncated text",
                )),
            )));
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body.as_deref(), Some("Empty-element truncated text"));
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("truncated"), "{out:?}");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(
            stored.body_text.as_deref(),
            Some("Empty-element truncated text")
        );
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);

        // Truncated=1 但没有可用文本：None + warning，不再 Fetch Type=2。
        let id = insert_message(
            &store,
            folder.id,
            "1:trunc_empty",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let transport = MockTransport::new().with_post(MockReply::Ok(body_response(
            "1",
            Some("1"),
            Some("1"),
            Some("1"),
            Some(WbxmlNode::new(PAGE_ASB, "Data")),
        )));
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body, None);
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("truncated"), "{out:?}");
        assert_eq!(transport.post_calls().len(), 1);
    }

    #[test]
    fn quote_body_falls_back_to_html_type2_and_caches_text_and_html() {
        let (_db, store, account_id, folder) = setup("quote_html");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let html = "<p>Hello <b>world</b> &amp; friends</p>";
        let transport = MockTransport::new().with_posts(vec![
            MockReply::Ok(text_response("1", Some("1"), Some("1"), None, None)),
            MockReply::Ok(text_response("1", Some("1"), Some("2"), None, Some(html))),
        ]);
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        let expected = html_to_text(html);
        assert_eq!(out.body.as_deref(), Some(expected.as_str()));
        assert!(out.warnings.is_empty());
        let calls = transport.post_calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].1,
            item_ops::build_fetch_body_request_default("1", "1:orig").unwrap()
        );
        assert_eq!(
            calls[1].1,
            item_ops::build_fetch_html_body_request_default("1", "1:orig").unwrap()
        );
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some(expected.as_str()));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(stored.body_html.as_deref(), Some(html));
        assert_eq!(stored.html_state, BODY_STATE_FULL);

        // Type=2 Truncated=1：body/html 都缓存 partial + warning。
        let id = insert_message(
            &store,
            folder.id,
            "1:trunc_html",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let transport = MockTransport::new().with_posts(vec![
            MockReply::Ok(text_response("1", None, Some("1"), None, Some(""))),
            MockReply::Ok(text_response(
                "1",
                None,
                Some("2"),
                Some("1"),
                Some("<p>Partial HTML</p>"),
            )),
        ]);
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(
            out.body.as_deref(),
            Some(html_to_text("<p>Partial HTML</p>").as_str())
        );
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("truncated"), "{out:?}");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);
        assert_eq!(stored.html_state, BODY_STATE_PARTIAL);

        // Type=2 无可读文本：仍缓存 HTML，但 body None + warning。
        let id = insert_message(
            &store,
            folder.id,
            "1:empty_html",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let transport = MockTransport::new().with_posts(vec![
            MockReply::Ok(text_response("1", None, Some("1"), None, None)),
            MockReply::Ok(text_response(
                "1",
                None,
                Some("2"),
                None,
                Some("<style>p{}</style>"),
            )),
        ]);
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body, None);
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("no readable text"), "{out:?}");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<style>p{}</style>"));
        assert_eq!(stored.body_state, BODY_STATE_MISSING);

        // Type=2 仅空白：无可读文本、不写缓存，且不能误报身份变化。
        let id = insert_message(
            &store,
            folder.id,
            "1:ws_html",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let transport = MockTransport::new().with_posts(vec![
            MockReply::Ok(text_response("1", None, Some("1"), None, None)),
            MockReply::Ok(text_response("1", None, Some("2"), None, Some("   \n\t"))),
        ]);
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body, None);
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("quote omitted"), "{out:?}");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);
        assert_eq!(stored.body_text, None);
        assert_eq!(stored.body_state, BODY_STATE_MISSING);
    }

    #[test]
    fn quote_body_strict_errors_propagate_before_type2_or_cache_write() {
        let (_db, store, account_id, folder) = setup("quote_err");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let sentinel = "QUOTE_SENTINEL_TEXT";
        let cases: Vec<(MockReply, i32)> = vec![
            (
                MockReply::Ok(text_response("5", None, Some("1"), None, Some(sentinel))),
                5,
            ),
            (
                MockReply::Ok(text_response(
                    "1",
                    Some("5"),
                    Some("1"),
                    None,
                    Some(sentinel),
                )),
                5,
            ),
            // Type 不匹配（请求 Type=1，返回 Type=2）。
            (
                MockReply::Ok(text_response("1", None, Some("2"), None, Some(sentinel))),
                5,
            ),
            // 缺 Type 节点。
            (
                MockReply::Ok(text_response("1", None, None, None, Some(sentinel))),
                5,
            ),
            // Truncated 非法布尔值仍严格拒绝。
            (
                MockReply::Ok(text_response(
                    "1",
                    None,
                    Some("1"),
                    Some("maybe"),
                    Some(sentinel),
                )),
                5,
            ),
            // 非法 UTF-8 Opaque。
            (
                MockReply::Ok(body_response(
                    "1",
                    None,
                    Some("1"),
                    None,
                    Some(WbxmlNode::opaque(PAGE_ASB, "Data", vec![0xff, 0xfe])),
                )),
                5,
            ),
            (MockReply::Err(Error::Auth("denied".to_string())), 3),
            (MockReply::Err(Error::Network("down".to_string())), 4),
            (MockReply::Err(Error::Protocol("bad body".to_string())), 5),
        ];
        for (index, (reply, expected_code)) in cases.into_iter().enumerate() {
            let transport = MockTransport::new().with_post(reply);
            let ctx = context_for(&store, account_id, id);
            let err = fetch_quote_body(&store, &transport, &ctx, false)
                .expect_err("strict fetch must fail");
            assert_eq!(err.exit_code(), expected_code, "case {index}: {err:?}");
            assert!(!err.to_string().contains(sentinel), "{err}");
            assert_eq!(
                transport.post_calls().len(),
                1,
                "no Type=2 fallback on errors, case {index}"
            );
            let stored = store.get_message(id).unwrap().unwrap();
            assert_eq!(stored.body_text, None);
            assert_eq!(stored.body_state, BODY_STATE_MISSING);
            assert_eq!(stored.body_html, None);
        }

        // Type=1 合法空 + Type=2 合法空 → None + warning。
        let transport = MockTransport::new().with_posts(vec![
            MockReply::Ok(text_response("1", None, Some("1"), None, None)),
            MockReply::Ok(text_response("1", None, Some("2"), None, None)),
        ]);
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body, None);
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("unavailable"), "{out:?}");
        assert_eq!(transport.post_calls().len(), 2);
    }

    #[test]
    fn quote_body_strict_fetch_over_http_never_leaks_body_or_redirect_location() {
        use crate::eas::transport::test_support::{MockResponse, MockServer};
        use crate::eas::transport::{Scheme, Transport, TransportConfig};
        use std::time::Duration;

        let (_db, store, account_id, folder) = setup("quote_http_leak");
        let id = insert_message(
            &store,
            folder.id,
            "1:orig",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        let ctx = context_for(&store, account_id, id);
        let sentinel = "HTTP_BODY_LOCATION_SENTINEL";

        let cases: Vec<(MockResponse, i32, usize)> = vec![
            (
                MockResponse::status(302, format!("redirect body {sentinel}"))
                    .header("Location", &format!("https://evil.example/{sentinel}")),
                5,
                1,
            ),
            (
                MockResponse::status(401, format!("auth body {sentinel}")),
                3,
                1,
            ),
            (
                MockResponse::status(404, format!("not found body {sentinel}")),
                5,
                1,
            ),
            (
                MockResponse::status(500, format!("server error body {sentinel}")),
                5,
                4,
            ),
        ];
        for (index, (response, expected_code, expected_requests)) in cases.into_iter().enumerate() {
            let server = MockServer::start(vec![response]);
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
            let err = fetch_quote_body(&store, &transport, &ctx, false).expect_err("must fail");
            assert_eq!(err.exit_code(), expected_code, "case {index}: {err:?}");
            let message = err.to_string();
            assert!(
                !message.contains(sentinel),
                "case {index}: error leaked response body or Location: {message}"
            );
            assert_eq!(server.request_count(), expected_requests, "case {index}");
            let requests = server.requests();
            assert!(
                requests[0].target.contains("Cmd=ItemOperations"),
                "case {index}: {}",
                requests[0].target
            );
        }
    }

    #[test]
    fn quote_body_skips_smime_encrypted_without_fetch_and_checks_identity_on_write() {
        let (_db, store, account_id, folder) = setup("quote_smime");
        let id = insert_message(
            &store,
            folder.id,
            "1:enc",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            Some("encrypted"),
        );
        let transport = MockTransport::new();
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body, None);
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("S/MIME encrypted"), "{out:?}");
        assert!(transport.post_calls().is_empty());

        // Fetch 期间邮件被替换/删除：identity-check 失败，不写缓存并返回错误。
        let id = insert_message(
            &store,
            folder.id,
            "1:gone",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_MISSING,
            None,
            None,
        );
        struct DeletingBodyTransport<'a> {
            store: &'a Store,
            folder_id: i64,
            server_id: &'a str,
            response: Vec<u8>,
        }
        impl CommandTransport for DeletingBodyTransport<'_> {
            fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
                self.store.delete_message(self.folder_id, self.server_id)?;
                Ok(self.response.clone())
            }
        }
        let transport = DeletingBodyTransport {
            store: &store,
            folder_id: folder.id,
            server_id: "1:gone",
            response: text_response("1", None, Some("1"), None, Some("body")),
        };
        let ctx = context_for(&store, account_id, id);
        let err = fetch_quote_body(&store, &transport, &ctx, false).unwrap_err();
        assert!(
            err.to_string().contains("changed") || err.to_string().contains("no longer exists"),
            "{err}"
        );
        assert!(store.get_message(id).unwrap().is_none());
    }

    #[test]
    fn resolve_local_message_for_reply_checks_account_draft_and_explicit_addresses() {
        let (_db, store, account_id, inbox, drafts) = setup_with_draft_folder("resolve_local");
        let inbox_id = insert_message(
            &store,
            inbox.id,
            "1:inbox",
            Some("Hello"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            None,
            None,
        );
        let draft_id = insert_message(
            &store,
            drafts.id,
            "2:draft",
            Some("Draft"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            Some("draft"),
            BODY_STATE_FULL,
            None,
            None,
        );
        let resolved =
            resolve_local_message_for_reply(&store, account_id, &inbox_id.to_string()).unwrap();
        assert_eq!(resolved.id, inbox_id);

        let err =
            resolve_local_message_for_reply(&store, account_id, &draft_id.to_string()).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("draft"), "{err}");

        let err = resolve_local_message_for_reply(&store, account_id, "99999").unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(err.to_string().contains("99999"), "{err}");

        // 其他账号的消息不可见。
        let other_account = store
            .upsert_account(
                "bob@example.com",
                "mail.example.com",
                "eascli-87654321",
                "eascli",
            )
            .unwrap();
        let other_folders = store
            .upsert_folders(
                other_account,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        let other_id = insert_message(
            &store,
            other_folders[0].id,
            "1:other",
            Some("Other"),
            Some("bob@example.com"),
            &["alice@example.com"],
            &[],
            Some("body"),
            BODY_STATE_FULL,
            None,
            None,
        );
        assert!(
            resolve_local_message_for_reply(&store, account_id, &other_id.to_string()).is_err()
        );
        assert_eq!(
            resolve_local_message_for_reply(&store, other_account, &other_id.to_string())
                .unwrap()
                .id,
            other_id
        );

        // 显式 CLI 地址解析：未提供与显式空串可区分；非法项报错且不回显地址。
        assert_eq!(parse_explicit_override("--to", None).unwrap(), None);
        assert_eq!(
            parse_explicit_override("--to", Some(&["".to_string()][..])).unwrap(),
            Some(Vec::new())
        );
        assert_eq!(
            parse_explicit_override(
                "--to",
                Some(&["\"Doe, Jane\" <Jane.Doe@Example.com>, Bob@Example.com".to_string()][..])
            )
            .unwrap(),
            Some(vec![
                "Jane.Doe@Example.com".to_string(),
                "Bob@Example.com".to_string()
            ])
        );
        let sentinel = "SECRET_BAD_ADDRESS@@Example.com";
        let err = parse_explicit_override("--to", Some(&[sentinel.to_string()][..])).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert!(!err.to_string().contains(sentinel), "{err}");
        let err =
            parse_explicit_addresses("--bcc", &["ok@example.com".to_string(), "bad@".to_string()])
                .unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
        assert!(!err.to_string().contains("ok@example.com"), "{err}");
    }

    #[test]
    fn quote_body_html_fallback_preserves_import_sentinel() {
        let (_db, store, account_id, folder) = setup("quote_import_sentinel");
        let id = insert_message(
            &store,
            folder.id,
            "1:import",
            Some("S"),
            Some("alice@example.com"),
            &["bob@example.com"],
            &[],
            None,
            BODY_STATE_IMPORT_INCOMPLETE,
            None,
            None,
        );
        let transport = MockTransport::new().with_posts(vec![
            MockReply::Ok(text_response("1", Some("1"), Some("1"), None, None)),
            MockReply::Ok(text_response(
                "1",
                None,
                Some("2"),
                None,
                Some("<p>Fetched <b>html</b> body</p>"),
            )),
        ]);
        let ctx = context_for(&store, account_id, id);
        let out = fetch_quote_body(&store, &transport, &ctx, false).unwrap();
        assert_eq!(out.body.as_deref(), Some("Fetched html body"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("Fetched html body"));
        assert_eq!(
            stored.body_html.as_deref(),
            Some("<p>Fetched <b>html</b> body</p>")
        );
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(stored.body_state, BODY_STATE_IMPORT_INCOMPLETE);
    }
}
