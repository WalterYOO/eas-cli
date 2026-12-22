//! 读信（DESIGN.md §4.4 / §6）：解析 `<id>`，正文不全时 ItemOperations Fetch 全文并落库。
//!
//! `<id>` 解析顺序：
//! 1. 纯数字先按本地 message id 查找（若存在）；
//! 2. 否则按 ServerId 唯一前缀匹配（全局）；不唯一给出候选列表报错，找不到给出可读错误。
//!
//! Fetch 失败时不丢本地已有正文：保留原 `body_text` / `body_state`，在结果里返回可读 warning。

use crate::eas::item_ops;
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::store::{MessageLookup, Store, StoredMessage, BODY_STATE_FULL, BODY_STATE_PARTIAL};

/// 读信结果。
#[derive(Debug, Clone)]
#[cfg(test)]
pub struct ReadOutcome {
    pub message: StoredMessage,
    /// 本次是否成功发起了 ItemOperations Fetch。
    pub fetched: bool,
    /// Fetch 返回的正文是否被截断（`Body/Truncated=1`）。
    pub truncated: bool,
    /// Fetch 失败或正文不完整时的可读警告（本地内容仍保留在 `message` 中）。
    pub fetch_warning: Option<String>,
}

/// Fetch 结果（不包含消息本身，便于 CLI 按需延迟解析凭据/创建 transport）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchOutcome {
    pub fetched: bool,
    pub truncated: bool,
    pub warning: Option<String>,
}

/// 默认读信/HTML 读信的汇总结果（沿用 `FetchOutcome` 的 plain 字段语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadFetchOutcome {
    /// 是否成功发起了纯文本 ItemOperations Fetch（与 `FetchOutcome.fetched` 一致）。
    pub fetched: bool,
    /// 纯文本 Fetch 是否截断。
    pub truncated: bool,
    /// 纯文本 Fetch 的警告。
    pub warning: Option<String>,
    /// 是否成功发起了 HTML ItemOperations Fetch。
    pub html_fetched: bool,
    /// HTML Fetch 是否截断。
    pub html_truncated: bool,
    /// HTML Fetch/回退的警告。
    pub html_warning: Option<String>,
    /// 是否使用 HTML 转换结果回填了 `body_text`。
    pub html_fallback_used: bool,
}

impl From<FetchOutcome> for ReadFetchOutcome {
    fn from(outcome: FetchOutcome) -> Self {
        Self {
            fetched: outcome.fetched,
            truncated: outcome.truncated,
            warning: outcome.warning,
            ..Self::default()
        }
    }
}

/// 是否需要 Fetch 全文：`--fetch` 强制，或 `body_state != full`。
pub fn needs_fetch(message: &StoredMessage, force_fetch: bool) -> bool {
    force_fetch || message.body_state != BODY_STATE_FULL
}

/// 是否需要 Fetch HTML：`--fetch` 强制，或 `html_state != full`。
pub fn needs_html_fetch(message: &StoredMessage, force_fetch: bool) -> bool {
    force_fetch || message.html_state != BODY_STATE_FULL
}

fn body_text_is_empty(message: &StoredMessage) -> bool {
    message
        .body_text
        .as_deref()
        .is_none_or(|text| text.trim().is_empty())
}

/// 解析 `<id>`（本地数字 id 优先，其次 ServerId 唯一前缀）。
pub fn resolve_message(store: &Store, query: &str) -> Result<StoredMessage> {
    let query = query.trim();
    if query.is_empty() {
        return Err(Error::Config("message id must not be empty".to_string()));
    }

    match store.get_message_by_ref(query)? {
        MessageLookup::Found(message) => Ok(*message),
        MessageLookup::NotFound => Err(Error::Config(format!(
            "message not found: {query}; run `eas-cli sync` to download messages and `eas-cli list` to see local ids"
        ))),
        MessageLookup::Ambiguous(matches) => {
            let count = matches.len();
            let mut candidates = Vec::new();
            for message in matches.iter().take(8) {
                let folder_name = store
                    .folder_by_id(message.folder_id)?
                    .map(|folder| folder.name)
                    .unwrap_or_else(|| format!("folder {}", message.folder_id));
                candidates.push(format!(
                    "id={} server_id={} folder={}",
                    message.id, message.server_id, folder_name
                ));
            }
            let suffix = if count > 8 { ", ..." } else { "" };
            Err(Error::Config(format!(
                "ambiguous message id prefix \"{query}\": matches {count} messages: {}{suffix}; \
                 use a longer ServerId prefix or the local id",
                candidates.join("; ")
            )))
        }
    }
}

/// CLI 命令解析得到的邮件 target（消息 + 所在文件夹内顺序序号）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub message: StoredMessage,
    /// 顺序序号（1 = 文件夹内最新）；`--id` 模式按消息所在文件夹计算。
    pub seq: Option<u32>,
}

/// 解析默认的顺序序号 target：1-based 正整数，0/负数/越界/非数字均报错。
///
/// 非数字错误会提示加 `--id` 才能按本地 id / ServerId 前缀解析。
pub fn parse_seq_target(raw: &str) -> Result<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput(
            "message target must not be empty; expected a sequence number \
             (1 = newest in folder), or pass --id to resolve by local message id / ServerId prefix"
                .to_string(),
        ));
    }
    if let Some(digits) = trimmed.strip_prefix('-') {
        if !digits.is_empty() && digits.chars().all(|ch| ch.is_ascii_digit()) {
            return Err(Error::InvalidInput(format!(
                "invalid sequence number \"{raw}\": must be a positive integer (1 = newest in folder)"
            )));
        }
    }
    if !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(Error::InvalidInput(format!(
            "invalid message target \"{raw}\": expected a sequence number \
             (1 = newest in folder), or pass --id to resolve by local message id / ServerId prefix"
        )));
    }
    let value: u64 = trimmed.parse().map_err(|_| {
        Error::InvalidInput(format!("invalid sequence number \"{raw}\": out of range"))
    })?;
    if value == 0 {
        return Err(Error::InvalidInput(
            "invalid sequence number 0: sequence numbers start at 1 (1 = newest in folder)"
                .to_string(),
        ));
    }
    u32::try_from(value).map_err(|_| {
        Error::InvalidInput(format!("invalid sequence number \"{raw}\": out of range"))
    })
}

/// 按 CLI 约定解析邮件 target：默认按文件夹内顺序序号（`folder_ref` 省略为收件箱）；
/// `by_id = true` 时走原有本地 message id / ServerId 唯一前缀全局解析（忽略 `folder_ref`）。
pub fn resolve_cli_target(
    store: &Store,
    account_id: i64,
    folder_ref: Option<&str>,
    target: &str,
    by_id: bool,
) -> Result<ResolvedTarget> {
    if by_id {
        let message = resolve_message(store, target)?;
        let seq = store.message_seq(message.folder_id, message.id)?;
        return Ok(ResolvedTarget { message, seq });
    }
    let seq = parse_seq_target(target)?;
    let folder = crate::service::sync::resolve_folder(store, account_id, folder_ref)?;
    let message = match store.message_by_seq(folder.id, seq)? {
        Some(message) => message,
        None => {
            let count = store.message_count(folder.id)?;
            return Err(Error::Config(format!(
                "message sequence {seq} not found in folder \"{}\" (server_id {}): out of range (folder has {count} message(s))",
                folder.name, folder.server_id
            )));
        }
    };
    Ok(ResolvedTarget {
        message,
        seq: Some(seq),
    })
}

/// 解析 `--latest`：当前文件夹最新一封（seq 1）；`oldest = true`（`--latest --reverse`）
/// 取最旧一封（当前文件夹中最大的 seq）。
pub fn resolve_latest_target(
    store: &Store,
    account_id: i64,
    folder_ref: Option<&str>,
    oldest: bool,
) -> Result<ResolvedTarget> {
    let folder = crate::service::sync::resolve_folder(store, account_id, folder_ref)?;
    let count = store.message_count(folder.id)?;
    if count == 0 {
        return Err(Error::Config(format!(
            "folder \"{}\" (server_id {}) has no messages",
            folder.name, folder.server_id
        )));
    }
    let seq = if oldest { count } else { 1 };
    let message = store.message_by_seq(folder.id, seq)?.ok_or_else(|| {
        Error::Db(format!(
            "message at sequence {seq} disappeared from folder {}",
            folder.id
        ))
    })?;
    Ok(ResolvedTarget {
        message,
        seq: Some(seq),
    })
}

/// 若需要则通过 ItemOperations Fetch 取全文，更新 DB 与内存里的消息。
///
/// 网络/协议错误不会直接返回 `Err`，而是返回带 `warning` 的 [`FetchOutcome`]，
/// 保留本地已有正文；数据库错误才返回 `Err`。
///
/// 只有非空 `Data` 且未截断才更新为 `body_state='full'`：
/// - `Truncated=1`：不标记 full（必要时保存截断文本为 partial），返回 warning 与 `truncated=true`；
/// - `Data` 缺失/为空（例如已知 S/MIME 加密邮件）：保持原 `body_state`/正文，返回 warning/hint；
/// - 已知 S/MIME 加密邮件的自动 Fetch 不请求服务器，保留 `smime_hint`。
pub fn ensure_full_body(
    store: &Store,
    transport: &dyn CommandTransport,
    message: &mut StoredMessage,
    force_fetch: bool,
) -> Result<FetchOutcome> {
    if !needs_fetch(message, force_fetch) {
        return Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: None,
        });
    }

    let encrypted = is_smime_encrypted(message);
    if encrypted && !force_fetch {
        return Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: Some(format!(
                "message {} is S/MIME encrypted; skipping body fetch and keeping existing body state",
                message.server_id
            )),
        });
    }

    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })?;
    let request =
        item_ops::build_fetch_body_request_default(&folder.server_id, &message.server_id)?;

    let result = transport
        .post("ItemOperations", &request, true)
        .and_then(|bytes| item_ops::parse_fetch_body_response(&bytes));

    match result {
        Ok(fetched_body) => {
            let truncated = fetched_body.truncated;
            let data = fetched_body.data;
            if encrypted {
                return Ok(FetchOutcome {
                    fetched: true,
                    truncated,
                    warning: Some(format!(
                        "fetched body for message {} is S/MIME encrypted; keeping existing body state",
                        message.server_id
                    )),
                });
            }
            if truncated {
                if let Some(text) = data.as_deref().filter(|text| !text.is_empty()) {
                    if message.body_state != BODY_STATE_FULL {
                        store.update_message_body_with_state(
                            message.id,
                            text,
                            BODY_STATE_PARTIAL,
                        )?;
                        message.body_text = Some(text.to_string());
                        message.body_state = BODY_STATE_PARTIAL.to_string();
                    }
                }
                return Ok(FetchOutcome {
                    fetched: true,
                    truncated: true,
                    warning: Some(format!(
                        "fetched body for message {} is truncated (estimated {} bytes, got {} bytes); keeping partial content",
                        message.server_id,
                        fetched_body.estimated_data_size,
                        data.as_deref().map(str::len).unwrap_or(0)
                    )),
                });
            }
            match data {
                Some(text) if !text.is_empty() => {
                    store.update_message_body(message.id, &text)?;
                    message.body_text = Some(text);
                    message.body_state = BODY_STATE_FULL.to_string();
                    Ok(FetchOutcome {
                        fetched: true,
                        truncated: false,
                        warning: None,
                    })
                }
                data => {
                    let reason = if data.is_some() {
                        "empty Data"
                    } else {
                        "missing Data"
                    };
                    let warning = match smime_hint(message) {
                        Some(hint) => format!(
                            "fetched body for message {} has {reason} ({hint}); keeping existing body state",
                            message.server_id
                        ),
                        None => format!(
                            "fetched body for message {} has {reason}; keeping existing body state",
                            message.server_id
                        ),
                    };
                    Ok(FetchOutcome {
                        fetched: true,
                        truncated: false,
                        warning: Some(warning),
                    })
                }
            }
        }
        Err(err) => Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: Some(format!(
                "failed to fetch full body for message {}: {err}; keeping locally cached content",
                message.server_id
            )),
        }),
    }
}

/// 若需要则通过 ItemOperations Fetch 取 HTML 正文（`BodyPreference/Type=2`），缓存到 DB。
///
/// 语义与 [`ensure_full_body`] 对齐：
/// - `force_fetch || html_state != full` 才请求；
/// - 成功非空且未截断 → `body_html` + `html_state='full'`；
/// - `Truncated=1` → 仅保存 `partial`（不把已有 `full` 降级）；
/// - 空/缺失 Data → 保留现状并返回 warning；
/// - 服务器返回的 `Body/Type` 明确不是 2（例如仍为 1）、或节点存在但无法解析（如 `300`）
///   → 不写入 `body_html`，返回 warning；只有 `Type` 节点完全缺失才按未知容忍；
/// - 已知 S/MIME 加密邮件的自动 Fetch 不请求服务器（保留 `smime_hint` 语义）；
///   `force_fetch` 时与其他 Fetch 一致会请求并在响应后提示加密、不缓存。
pub fn ensure_html_body(
    store: &Store,
    transport: &dyn CommandTransport,
    message: &mut StoredMessage,
    force_fetch: bool,
) -> Result<FetchOutcome> {
    if !needs_html_fetch(message, force_fetch) {
        return Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: None,
        });
    }

    let encrypted = is_smime_encrypted(message);
    if encrypted && !force_fetch {
        return Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: Some(format!(
                "message {} is S/MIME encrypted; skipping HTML body fetch and keeping existing HTML state",
                message.server_id
            )),
        });
    }

    let folder = store.folder_by_id(message.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            message.id, message.folder_id
        ))
    })?;
    let request =
        item_ops::build_fetch_html_body_request_default(&folder.server_id, &message.server_id)?;

    let result = transport
        .post("ItemOperations", &request, true)
        .and_then(|bytes| item_ops::parse_fetch_body_response(&bytes));

    match result {
        Ok(fetched_body) => {
            let truncated = fetched_body.truncated;
            let data = fetched_body.data;
            if encrypted {
                return Ok(FetchOutcome {
                    fetched: true,
                    truncated,
                    warning: Some(format!(
                        "fetched HTML body for message {} is S/MIME encrypted; keeping existing HTML state",
                        message.server_id
                    )),
                });
            }
            if fetched_body.body_type != Some(item_ops::BODY_TYPE_HTML) {
                let type_warning = if let Some(body_type) = fetched_body.body_type {
                    Some(format!(
                        "server returned body type {} instead of HTML (2) for message {}; keeping existing HTML state",
                        body_type, message.server_id
                    ))
                } else {
                    fetched_body.body_type_raw.as_deref().map(|raw| {
                        format!(
                            "server returned invalid body type {:?} instead of HTML (2) for message {}; keeping existing HTML state",
                            raw, message.server_id
                        )
                    })
                };
                if let Some(warning) = type_warning {
                    return Ok(FetchOutcome {
                        fetched: true,
                        truncated,
                        warning: Some(warning),
                    });
                }
            }
            if truncated {
                if let Some(html) = data.as_deref().filter(|html| !html.is_empty()) {
                    if message.html_state != BODY_STATE_FULL {
                        store.update_message_html(message.id, html, BODY_STATE_PARTIAL)?;
                        message.body_html = Some(html.to_string());
                        message.html_state = BODY_STATE_PARTIAL.to_string();
                    }
                }
                return Ok(FetchOutcome {
                    fetched: true,
                    truncated: true,
                    warning: Some(format!(
                        "fetched HTML body for message {} is truncated (estimated {} bytes, got {} bytes); keeping partial HTML content",
                        message.server_id,
                        fetched_body.estimated_data_size,
                        data.as_deref().map(str::len).unwrap_or(0)
                    )),
                });
            }
            match data {
                Some(html) if !html.is_empty() => {
                    store.update_message_html(message.id, &html, BODY_STATE_FULL)?;
                    message.body_html = Some(html);
                    message.html_state = BODY_STATE_FULL.to_string();
                    Ok(FetchOutcome {
                        fetched: true,
                        truncated: false,
                        warning: None,
                    })
                }
                data => {
                    let reason = if data.is_some() {
                        "empty Data"
                    } else {
                        "missing Data"
                    };
                    let warning = match smime_hint(message) {
                        Some(hint) => format!(
                            "fetched HTML body for message {} has {reason} ({hint}); keeping existing HTML state",
                            message.server_id
                        ),
                        None => format!(
                            "fetched HTML body for message {} has {reason}; keeping existing HTML state",
                            message.server_id
                        ),
                    };
                    Ok(FetchOutcome {
                        fetched: true,
                        truncated: false,
                        warning: Some(warning),
                    })
                }
            }
        }
        Err(err) => Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: Some(format!(
                "failed to fetch HTML body for message {}: {err}; keeping locally cached content",
                message.server_id
            )),
        }),
    }
}

/// 默认读信：先走纯文本 Fetch；纯文本仍缺失/为空时回退到 HTML Fetch 并转成文本写回。
///
/// - 已有非空 `body_text`（即使 `partial`）不额外请求 HTML；
/// - 已知 S/MIME 加密邮件的自动路径不请求 HTML；
/// - HTML 完整且转换结果非空 → `body_text` + `body_state='full'`；HTML 仅 partial → 只写 `partial`；
/// - 已有缓存 HTML 且 `body_text` 为空时本地转换，不联网。
pub fn ensure_read_body(
    store: &Store,
    transport: &dyn CommandTransport,
    message: &mut StoredMessage,
    force_fetch: bool,
) -> Result<ReadFetchOutcome> {
    let plain = ensure_full_body(store, transport, message, force_fetch)?;
    let mut outcome = ReadFetchOutcome::from(plain);

    if !body_text_is_empty(message) {
        return Ok(outcome);
    }
    let encrypted = is_smime_encrypted(message);
    if encrypted && !force_fetch {
        return Ok(outcome);
    }

    if message.html_state == BODY_STATE_FULL
        && message
            .body_html
            .as_deref()
            .is_some_and(|html| !html.is_empty())
    {
        outcome.html_fallback_used = apply_html_fallback(store, message)?;
        return Ok(outcome);
    }

    if needs_html_fetch(message, false) {
        let html = ensure_html_body(store, transport, message, false)?;
        outcome.html_fetched = html.fetched;
        outcome.html_truncated = html.truncated;
        outcome.html_warning = html.warning;
        outcome.html_fallback_used = apply_html_fallback(store, message)?;
    }
    Ok(outcome)
}

/// `--html` 读信：需要时 Fetch HTML（`--fetch` 同时强制刷新纯文本与 HTML）。
pub fn ensure_html_read(
    store: &Store,
    transport: &dyn CommandTransport,
    message: &mut StoredMessage,
    force_fetch: bool,
) -> Result<ReadFetchOutcome> {
    let mut outcome = ReadFetchOutcome::default();
    if force_fetch {
        let plain = ensure_full_body(store, transport, message, true)?;
        outcome = ReadFetchOutcome::from(plain);
    }
    let html = ensure_html_body(store, transport, message, force_fetch)?;
    outcome.html_fetched = html.fetched;
    outcome.html_truncated = html.truncated;
    outcome.html_warning = html.warning;
    Ok(outcome)
}

/// 用已缓存的 HTML 转换出的可读文本回填空的 `body_text`（本地操作，不联网）。
pub fn apply_html_fallback(store: &Store, message: &mut StoredMessage) -> Result<bool> {
    if !body_text_is_empty(message) {
        return Ok(false);
    }
    let Some(html) = message.body_html.clone().filter(|html| !html.is_empty()) else {
        return Ok(false);
    };
    let text = crate::html_text::html_to_text(&html);
    if text.trim().is_empty() {
        return Ok(false);
    }
    let body_state = if message.html_state == BODY_STATE_FULL {
        BODY_STATE_FULL
    } else {
        BODY_STATE_PARTIAL
    };
    store.update_message_html_and_body(
        message.id,
        &html,
        &message.html_state,
        &text,
        body_state,
    )?;
    message.body_text = Some(text);
    message.body_state = body_state.to_string();
    Ok(true)
}

/// 便捷组合：解析 `<id>` + Fetch（带 mock transport 的 service 测试与调用方使用）。
#[cfg(test)]
pub fn read_message(
    store: &Store,
    transport: &dyn CommandTransport,
    query: &str,
    force_fetch: bool,
) -> Result<ReadOutcome> {
    let mut message = resolve_message(store, query)?;
    let fetch = ensure_full_body(store, transport, &mut message, force_fetch)?;
    Ok(ReadOutcome {
        message,
        fetched: fetch.fetched,
        truncated: fetch.truncated,
        fetch_warning: fetch.warning,
    })
}

/// 按 `smime` 字段与附件名（basename 精确匹配 `.p7m` / `.p7s`）判断 S/MIME 类型。
fn smime_kind_from_message(message: &StoredMessage) -> Option<crate::smime::SmimeKind> {
    let names = message.attachments.iter().flat_map(|attachment| {
        [
            attachment.display_name.as_deref(),
            Some(attachment.file_reference.as_str()),
        ]
        .into_iter()
        .flatten()
    });
    crate::smime::detect_kind_from_names(message.smime.as_deref(), names)
}

/// 判断是否已知为 S/MIME 加密邮件（字段或 `smime.p7m` 附件）。
pub fn is_smime_encrypted(message: &StoredMessage) -> bool {
    smime_kind_from_message(message) == Some(crate::smime::SmimeKind::Encrypted)
}

/// S/MIME 提示。
///
/// 依据 `message.smime`（旧数据库未记录时为 NULL）或附件名 `smime.p7m` / `smime.p7s` 判断；
/// 只描述已知类型，不承诺具体阶段或处理结果。
pub fn smime_hint(message: &StoredMessage) -> Option<&'static str> {
    match smime_kind_from_message(message) {
        Some(crate::smime::SmimeKind::Encrypted) => Some("S/MIME encrypted message"),
        Some(crate::smime::SmimeKind::Signed) => Some("S/MIME signed message"),
        None => match message.smime.as_deref() {
            Some(_) => Some("S/MIME message"),
            None => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Folder;
    use crate::eas::transport::CommandTransport;
    use crate::store::{NewMessage, BODY_STATE_MISSING, BODY_STATE_PARTIAL};
    use crate::wbxml::{self, encode, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_IO: u8 = tokens::PAGE_ITEM_OPERATIONS;
    const PAGE_AS: u8 = tokens::PAGE_AIRSYNC;
    const PAGE_ASB: u8 = tokens::PAGE_AIRSYNC_BASE;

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
                None => Ok(Vec::new()),
            }
        }
    }

    fn fetch_response(status: &str, body: Option<&str>) -> Vec<u8> {
        let mut props = vec![WbxmlNode::text(tokens::PAGE_EMAIL, "Subject", "Test")];
        if let Some(body) = body {
            props.push(WbxmlNode::with_children(
                PAGE_ASB,
                "Body",
                vec![
                    WbxmlNode::text(PAGE_ASB, "Type", "1"),
                    WbxmlNode::text(PAGE_ASB, "Data", body),
                ],
            ));
        }
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", status),
                WbxmlNode::text(PAGE_AS, "CollectionId", "1"),
                WbxmlNode::text(PAGE_AS, "ServerId", "1:abc"),
                WbxmlNode::with_children(PAGE_IO, "Properties", props),
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).expect("encode fetch response")
    }

    fn fetch_response_body_node(status: &str, body: Option<WbxmlNode>) -> Vec<u8> {
        let mut props = vec![WbxmlNode::text(tokens::PAGE_EMAIL, "Subject", "Test")];
        if let Some(body) = body {
            props.push(body);
        }
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", status),
                WbxmlNode::text(PAGE_AS, "CollectionId", "1"),
                WbxmlNode::text(PAGE_AS, "ServerId", "1:abc"),
                WbxmlNode::with_children(PAGE_IO, "Properties", props),
            ],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).expect("encode fetch response")
    }

    fn body_node(children: Vec<WbxmlNode>) -> WbxmlNode {
        WbxmlNode::with_children(PAGE_ASB, "Body", children)
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-read-test-{}-{}-{}",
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

    fn setup(name: &str) -> (TempDb, Store, i64) {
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
        (db, store, folders[0].id)
    }

    fn insert_message(
        store: &Store,
        folder_id: i64,
        server_id: &str,
        body_state: &str,
        body_text: Option<&str>,
    ) -> i64 {
        store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: Some(format!("Subject {server_id}")),
                    from_addr: Some("Alice <alice@example.com>".to_string()),
                    to_addrs: vec!["bob@example.com".to_string()],
                    cc_addrs: vec![],
                    received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
                    read: false,
                    importance: 1,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: body_text.map(str::to_string),
                    body_state: body_state.to_string(),
                    has_attachments: false,
                    smime: None,
                    attachments: vec![],
                    present: crate::eas::models::PresentFields::all(),
                },
            )
            .unwrap()
    }

    #[test]
    fn partial_body_triggers_fetch_and_full_does_not_refetch() {
        let (_db, store, folder_id) = setup("fetch_partial");
        let id = insert_message(&store, folder_id, "1:abc", BODY_STATE_PARTIAL, Some("part"));
        let transport =
            MockTransport::new(vec![MockReply::Ok(fetch_response("1", Some("full body")))]);

        let outcome = read_message(&store, &transport, &id.to_string(), false).expect("read");
        assert!(outcome.fetched);
        assert!(outcome.fetch_warning.is_none());
        assert_eq!(outcome.message.body_text.as_deref(), Some("full body"));
        assert_eq!(outcome.message.body_state, BODY_STATE_FULL);

        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("full body"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ItemOperations");
        assert!(requests[0].2, "fetch must be idempotent");
        let nodes = wbxml::decode(&requests[0].1).expect("decode fetch request");
        let root = &nodes[0];
        let fetch = root.child_named(PAGE_IO, "Fetch").expect("Fetch element");
        assert_eq!(
            fetch
                .child_named(PAGE_IO, "Store")
                .and_then(WbxmlNode::text_value),
            Some("Mailbox")
        );
        assert_eq!(
            fetch
                .child_named(PAGE_AS, "CollectionId")
                .and_then(WbxmlNode::text_value),
            Some("1")
        );
        assert_eq!(
            fetch
                .child_named(PAGE_AS, "ServerId")
                .and_then(WbxmlNode::text_value),
            Some("1:abc")
        );
        assert_eq!(
            fetch
                .find(PAGE_ASB, "TruncationSize")
                .and_then(WbxmlNode::text_value),
            Some("50000")
        );

        // 已 full：不再 Fetch。
        let outcome2 = read_message(&store, &transport, "1:abc", false).expect("read full");
        assert!(!outcome2.fetched);
        assert!(outcome2.fetch_warning.is_none());
        assert_eq!(outcome2.message.body_text.as_deref(), Some("full body"));
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn missing_body_fetches_and_force_fetch_refetches() {
        let (_db, store, folder_id) = setup("fetch_missing");
        let id = insert_message(&store, folder_id, "1:xyz", BODY_STATE_MISSING, None);
        let transport = MockTransport::new(vec![
            MockReply::Ok(fetch_response("1", Some("first"))),
            MockReply::Ok(fetch_response("1", Some("second"))),
        ]);

        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert_eq!(outcome.message.body_text.as_deref(), Some("first"));

        // 已 full，但 --fetch 强制重新取。
        let outcome = read_message(&store, &transport, &id.to_string(), true).unwrap();
        assert!(outcome.fetched);
        assert_eq!(outcome.message.body_text.as_deref(), Some("second"));
        assert_eq!(transport.requests().len(), 2);
        assert_eq!(
            store.get_message(id).unwrap().unwrap().body_text.as_deref(),
            Some("second")
        );
    }

    #[test]
    fn fetch_failure_keeps_local_body_and_returns_warning() {
        let (_db, store, folder_id) = setup("fetch_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:abc",
            BODY_STATE_PARTIAL,
            Some("local part"),
        );

        // 协议错误（Fetch Status=9）。
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response("9", Some("x")))]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(!outcome.fetched);
        let warning = outcome.fetch_warning.expect("warning");
        assert!(warning.contains("failed to fetch"));
        assert!(warning.contains('9'));
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("local part"));
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);

        // 网络错误。
        let transport = MockTransport::new(vec![MockReply::Err("connection refused".to_string())]);
        let outcome = read_message(&store, &transport, "1:abc", false).unwrap();
        assert!(!outcome.fetched);
        let warning = outcome.fetch_warning.expect("warning");
        assert!(warning.contains("connection refused"));
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
    }

    #[test]
    fn resolve_prefers_local_id_then_server_id_prefix() {
        let (_db, store, folder_id) = setup("resolve");
        let first_id = insert_message(&store, folder_id, "zzz-server", BODY_STATE_FULL, Some("a"));
        let second_id = insert_message(&store, folder_id, "1:abc", BODY_STATE_FULL, Some("b"));
        let third_id = insert_message(&store, folder_id, "1:abd", BODY_STATE_FULL, Some("c"));
        let fourth_id = insert_message(&store, folder_id, "999xyz", BODY_STATE_FULL, Some("d"));
        assert_eq!(first_id, 1);
        assert_eq!(second_id, 2);

        // 纯数字优先按本地 id（即便有 ServerId 以 "1" 开头）。
        let by_local = resolve_message(&store, "1").unwrap();
        assert_eq!(by_local.server_id, "zzz-server");

        // ServerId 唯一前缀。
        let by_prefix = resolve_message(&store, "999").unwrap();
        assert_eq!(by_prefix.server_id, "999xyz");
        assert_eq!(by_prefix.id, fourth_id);

        // 唯一前缀（含冒号）。
        let by_prefix = resolve_message(&store, "1:ab").unwrap_err();
        // "1:abc" 与 "1:abd" 两个匹配 → ambiguous。
        assert!(matches!(by_prefix, Error::Config(_)));
        assert!(by_prefix.to_string().contains("ambiguous"));
        assert!(by_prefix.to_string().contains("1:abc"));
        assert!(by_prefix.to_string().contains("1:abd"));

        assert_eq!(resolve_message(&store, "1:abc").unwrap().id, second_id);
        assert_eq!(resolve_message(&store, "1:abd").unwrap().id, third_id);

        let missing = resolve_message(&store, "does-not-exist").unwrap_err();
        assert!(matches!(missing, Error::Config(_)));
        assert!(missing.to_string().contains("not found"));
        let empty = resolve_message(&store, "   ").unwrap_err();
        assert!(matches!(empty, Error::Config(_)));
    }

    #[test]
    fn parse_seq_target_validates_positive_one_based_values() {
        assert_eq!(parse_seq_target("1").unwrap(), 1);
        assert_eq!(parse_seq_target(" 12 ").unwrap(), 12);
        assert_eq!(parse_seq_target("4294967295").unwrap(), u32::MAX);

        for invalid in ["0", "-1", "-99", "abc", "", "   ", "1.5", "4294967296"] {
            let err = parse_seq_target(invalid).unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{invalid}: {err}");
        }
        let hint = parse_seq_target("abc").unwrap_err().to_string();
        assert!(hint.contains("--id"), "{hint}");
        assert!(
            parse_seq_target("0")
                .unwrap_err()
                .to_string()
                .contains("start at 1"),
            "{}",
            parse_seq_target("0").unwrap_err()
        );
        assert!(parse_seq_target("-1")
            .unwrap_err()
            .to_string()
            .contains("positive integer"));
        assert!(parse_seq_target("4294967296")
            .unwrap_err()
            .to_string()
            .contains("out of range"));
    }

    #[test]
    fn resolve_cli_target_uses_folder_seq_latest_and_id_compatibility() {
        let (_db, store, inbox_id) = setup("cli_target");
        let account_id = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap()
            .id;
        let folders = store
            .upsert_folders(
                account_id,
                &[
                    Folder {
                        server_id: "5".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "垃圾邮件".to_string(),
                        folder_type: 12,
                    },
                    Folder {
                        server_id: "6".to_string(),
                        parent_id: "0".to_string(),
                        display_name: "空文件夹".to_string(),
                        folder_type: 3,
                    },
                ],
            )
            .unwrap();
        let junk_id = folders
            .iter()
            .find(|folder| folder.server_id == "5")
            .unwrap()
            .id;
        let empty_id = folders
            .iter()
            .find(|folder| folder.server_id == "6")
            .unwrap()
            .id;
        let insert = |folder_id: i64, server_id: &str, received_at: &str, subject: &str| {
            store
                .upsert_message(
                    folder_id,
                    &NewMessage {
                        server_id: server_id.to_string(),
                        subject: Some(subject.to_string()),
                        from_addr: Some("Alice <alice@example.com>".to_string()),
                        received_at: Some(received_at.to_string()),
                        body_text: Some("full body".to_string()),
                        body_state: BODY_STATE_FULL.to_string(),
                        present: crate::eas::models::PresentFields::all(),
                        ..NewMessage::default()
                    },
                )
                .unwrap()
        };
        let id_new = insert(inbox_id, "1:new", "2026-12-21T00:00:00Z", "Newest");
        let _id_tie_a = insert(inbox_id, "1:tieA", "2026-12-20T10:00:00Z", "Tie A");
        let id_tie_b = insert(inbox_id, "1:tieB", "2026-12-20T10:00:00Z", "Tie B");
        let id_old = insert(inbox_id, "1:old", "2026-12-18T00:00:00Z", "Old");
        let _id_junk = insert(junk_id, "5:junk", "2027-01-01T00:00:00Z", "Junk newest");

        // 默认收件箱 + 由新到旧序号。
        let first = resolve_cli_target(&store, account_id, None, "1", false).unwrap();
        assert_eq!(first.message.id, id_new);
        assert_eq!(first.message.server_id, "1:new");
        assert_eq!(first.seq, Some(1));
        let second = resolve_cli_target(&store, account_id, None, "2", false).unwrap();
        assert_eq!(second.message.id, id_tie_b);
        assert_eq!(second.seq, Some(2));

        // -f 指定文件夹决定序号作用域。
        let junk_first =
            resolve_cli_target(&store, account_id, Some("垃圾邮件"), "1", false).unwrap();
        assert_eq!(junk_first.message.server_id, "5:junk");
        assert_eq!(junk_first.seq, Some(1));
        let junk_by_id =
            resolve_cli_target(&store, account_id, Some("垃圾邮件"), "5", false).unwrap_err();
        assert!(
            junk_by_id.to_string().contains("sequence 5"),
            "{junk_by_id}"
        );

        // 非法/越界 target。
        let non_numeric = resolve_cli_target(&store, account_id, None, "abc", false).unwrap_err();
        assert!(matches!(non_numeric, Error::InvalidInput(_)));
        assert!(non_numeric.to_string().contains("--id"));
        let out_of_range = resolve_cli_target(&store, account_id, None, "9", false).unwrap_err();
        assert!(matches!(out_of_range, Error::Config(_)));
        assert!(out_of_range.to_string().contains("message sequence 9"));
        assert!(out_of_range.to_string().contains("收件箱"));

        // --id 兼容旧语义：本地 id 优先、ServerId 唯一前缀、歧义报错；忽略 -f。
        let by_local = resolve_cli_target(
            &store,
            account_id,
            Some("垃圾邮件"),
            &id_old.to_string(),
            true,
        )
        .unwrap();
        assert_eq!(by_local.message.id, id_old);
        assert_eq!(by_local.seq, Some(4));
        let by_prefix =
            resolve_cli_target(&store, account_id, Some("垃圾邮件"), "1:ne", true).unwrap();
        assert_eq!(by_prefix.message.id, id_new);
        assert_eq!(by_prefix.seq, Some(1));
        let ambiguous = resolve_cli_target(&store, account_id, None, "1:tie", true).unwrap_err();
        assert!(ambiguous.to_string().contains("ambiguous"), "{ambiguous}");
        assert!(ambiguous.to_string().contains("1:tieA"));
        assert!(ambiguous.to_string().contains("1:tieB"));
        let missing = resolve_cli_target(&store, account_id, None, "1:nope", true).unwrap_err();
        assert!(missing.to_string().contains("not found"), "{missing}");

        // --latest / --latest --reverse（最旧）。
        let latest = resolve_latest_target(&store, account_id, None, false).unwrap();
        assert_eq!(latest.message.id, id_new);
        assert_eq!(latest.seq, Some(1));
        let oldest = resolve_latest_target(&store, account_id, None, true).unwrap();
        assert_eq!(oldest.message.id, id_old);
        assert_eq!(oldest.seq, Some(4));
        let junk_latest =
            resolve_latest_target(&store, account_id, Some("垃圾邮件"), false).unwrap();
        assert_eq!(junk_latest.message.server_id, "5:junk");
        assert_eq!(junk_latest.seq, Some(1));
        let empty = resolve_latest_target(&store, account_id, Some("空文件夹"), false).unwrap_err();
        assert!(empty.to_string().contains("no messages"), "{empty}");
        assert_eq!(store.message_count(empty_id).unwrap(), 0);
    }

    #[test]
    fn smime_hint_detects_field_and_attachment_names() {
        let mut message = StoredMessage {
            id: 1,
            folder_id: 1,
            server_id: "1:abc".to_string(),
            subject: None,
            from_addr: None,
            to_addrs: vec![],
            cc_addrs: vec![],
            received_at: None,
            read: false,
            importance: 1,
            message_class: None,
            body_text: None,
            body_state: BODY_STATE_MISSING.to_string(),
            body_html: None,
            html_state: BODY_STATE_MISSING.to_string(),
            has_attachments: false,
            smime: None,
            attachments: vec![],
        };
        assert!(smime_hint(&message).is_none());

        message.smime = Some("encrypted".to_string());
        assert_eq!(smime_hint(&message), Some("S/MIME encrypted message"));
        message.smime = Some("signed".to_string());
        assert_eq!(smime_hint(&message), Some("S/MIME signed message"));
        message.smime = Some("other".to_string());
        assert_eq!(smime_hint(&message), Some("S/MIME message"));
        message.smime = None;

        message.attachments = vec![crate::store::StoredAttachment {
            id: 1,
            display_name: Some("smime.p7m".to_string()),
            file_reference: "ref".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert_eq!(smime_hint(&message), Some("S/MIME encrypted message"));
        assert!(is_smime_encrypted(&message));

        message.attachments = vec![crate::store::StoredAttachment {
            id: 2,
            display_name: Some("smime.p7s".to_string()),
            file_reference: "ref2".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert_eq!(smime_hint(&message), Some("S/MIME signed message"));
        assert!(!is_smime_encrypted(&message));

        // `.p7m.txt` 不是 S/MIME 附件名。
        message.attachments = vec![crate::store::StoredAttachment {
            id: 4,
            display_name: Some("smime.p7m.txt".to_string()),
            file_reference: "ref4".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert!(smime_hint(&message).is_none());
        assert!(!is_smime_encrypted(&message));

        message.attachments = vec![crate::store::StoredAttachment {
            id: 3,
            display_name: Some("report.pdf".to_string()),
            file_reference: "ref3".to_string(),
            size: None,
            is_inline: false,
            content_id: None,
            local_path: None,
        }];
        assert!(smime_hint(&message).is_none());
    }
    #[test]
    fn truncated_fetch_keeps_partial_state_and_warns() {
        let (_db, store, folder_id) = setup("fetch_truncated");
        let id = insert_message(
            &store,
            folder_id,
            "1:abc",
            BODY_STATE_PARTIAL,
            Some("local part"),
        );
        let truncated_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "500"),
            WbxmlNode::text(PAGE_ASB, "Truncated", "1"),
            WbxmlNode::text(PAGE_ASB, "Data", "new partial"),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(truncated_body),
        ))]);

        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert!(outcome.truncated);
        let warning = outcome.fetch_warning.expect("truncated warning");
        assert!(warning.contains("truncated"), "warning={warning}");
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("new partial"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);
        assert_eq!(stored.body_text.as_deref(), Some("new partial"));

        // 已有 full 强制 Fetch 遇到截断时不得降级，保留原 full 正文。
        let full_id = insert_message(
            &store,
            folder_id,
            "1:full",
            BODY_STATE_FULL,
            Some("already full"),
        );
        let truncated_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "500"),
            WbxmlNode::text(PAGE_ASB, "Truncated", "1"),
            WbxmlNode::text(PAGE_ASB, "Data", "short"),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(truncated_body),
        ))]);
        let outcome = read_message(&store, &transport, &full_id.to_string(), true).unwrap();
        assert!(outcome.truncated);
        assert!(outcome.fetch_warning.is_some());
        assert_eq!(outcome.message.body_state, BODY_STATE_FULL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("already full"));
    }

    #[test]
    fn empty_or_missing_fetch_data_keeps_existing_state_and_warns() {
        let (_db, store, folder_id) = setup("fetch_empty_data");
        let id = insert_message(
            &store,
            folder_id,
            "1:abc",
            BODY_STATE_PARTIAL,
            Some("local part"),
        );

        // 显式空 Data：不写 full，不覆盖本地正文。
        let empty_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "0"),
            WbxmlNode::text(PAGE_ASB, "Data", ""),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(empty_body),
        ))]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert!(!outcome.truncated);
        let warning = outcome.fetch_warning.expect("empty Data warning");
        assert!(warning.contains("empty Data"), "warning={warning}");
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);
        assert_eq!(stored.body_text.as_deref(), Some("local part"));

        // Data 节点缺失：同样保持原状态并给出提示。
        let missing_body = body_node(vec![
            WbxmlNode::text(PAGE_ASB, "Type", "1"),
            WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", "0"),
        ]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(missing_body),
        ))]);
        let outcome = read_message(&store, &transport, "1:abc", false).unwrap();
        assert!(outcome.fetched);
        let warning = outcome.fetch_warning.expect("missing Data warning");
        assert!(warning.contains("missing Data"), "warning={warning}");
        assert_eq!(outcome.message.body_state, BODY_STATE_PARTIAL);
        assert_eq!(outcome.message.body_text.as_deref(), Some("local part"));
    }

    #[test]
    fn smime_encrypted_automatic_fetch_skips_and_keeps_accurate_hint() {
        let (_db, store, folder_id) = setup("fetch_smime");
        let id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:enc".to_string(),
                    subject: Some("Encrypted".to_string()),
                    body_text: None,
                    body_state: BODY_STATE_MISSING.to_string(),
                    has_attachments: true,
                    attachments: vec![crate::store::NewAttachment {
                        display_name: Some("smime.p7m".to_string()),
                        file_reference: "ref-p7m".to_string(),
                        size: Some(0),
                        is_inline: false,
                        content_id: None,
                    }],
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let transport = MockTransport::new(vec![]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(!outcome.fetched);
        let warning = outcome.fetch_warning.expect("smime warning");
        assert!(warning.contains("S/MIME encrypted"), "warning={warning}");
        assert!(!warning.contains("P8"), "warning={warning}");
        assert!(
            warning.contains("keeping existing body state"),
            "warning={warning}"
        );
        assert_eq!(outcome.message.body_state, BODY_STATE_MISSING);
        assert!(transport.requests().is_empty());
        let hint = smime_hint(&outcome.message).expect("smime hint");
        assert_eq!(hint, "S/MIME encrypted message");
        assert!(!hint.contains("P8"));
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_state, BODY_STATE_MISSING);
    }

    #[test]
    fn raw_fetch_fixture_updates_full_body() {
        let (_db, store, folder_id) = setup("fetch_raw_fixture");
        let id = insert_message(
            &store,
            folder_id,
            "1:1001",
            BODY_STATE_PARTIAL,
            Some("old part"),
        );
        let raw = include_bytes!("../../tests/fixtures/fetch_body_raw.wbxml").to_vec();
        let transport = MockTransport::new(vec![MockReply::Ok(raw)]);
        let outcome = read_message(&store, &transport, &id.to_string(), false).unwrap();
        assert!(outcome.fetched);
        assert!(!outcome.truncated);
        assert!(outcome.fetch_warning.is_none());
        assert_eq!(
            outcome.message.body_text.as_deref(),
            Some("Full synthetic body....")
        );
        assert_eq!(outcome.message.body_state, BODY_STATE_FULL);
        assert_eq!(
            store.get_message(id).unwrap().unwrap().body_state,
            BODY_STATE_FULL
        );
    }

    fn body_with_type(
        body_type: &str,
        data: Option<&str>,
        truncated: Option<&str>,
        estimated: Option<&str>,
    ) -> WbxmlNode {
        let mut children = vec![WbxmlNode::text(PAGE_ASB, "Type", body_type)];
        if let Some(estimated) = estimated {
            children.push(WbxmlNode::text(PAGE_ASB, "EstimatedDataSize", estimated));
        }
        if let Some(truncated) = truncated {
            children.push(WbxmlNode::text(PAGE_ASB, "Truncated", truncated));
        }
        if let Some(data) = data {
            children.push(WbxmlNode::text(PAGE_ASB, "Data", data));
        }
        body_node(children)
    }

    fn request_body_type_and_truncation(raw: &[u8]) -> (Option<String>, Option<String>) {
        let nodes = wbxml::decode(raw).expect("decode fetch request");
        let fetch = nodes[0]
            .child_named(PAGE_IO, "Fetch")
            .expect("Fetch element");
        (
            fetch
                .find(PAGE_ASB, "Type")
                .and_then(WbxmlNode::text_value)
                .map(str::to_string),
            fetch
                .find(PAGE_ASB, "TruncationSize")
                .and_then(WbxmlNode::text_value)
                .map(str::to_string),
        )
    }

    fn html_only_replies() -> Vec<MockReply> {
        let empty_plain = body_with_type("1", Some(""), None, Some("0"));
        let html = body_with_type(
            "2",
            Some("<html><body><p>Hello <b>HTML</b> &amp; more</p></body></html>"),
            None,
            Some("55"),
        );
        vec![
            MockReply::Ok(fetch_response_body_node("1", Some(empty_plain))),
            MockReply::Ok(fetch_response_body_node("1", Some(html))),
        ]
    }

    #[test]
    fn html_only_message_falls_back_to_html_and_caches_both_bodies() {
        let (_db, store, folder_id) = setup("html_only");
        let id = insert_message(&store, folder_id, "1:html", BODY_STATE_MISSING, None);
        let transport = MockTransport::new(html_only_replies());
        let mut message = store.get_message(id).unwrap().unwrap();

        let outcome = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(outcome.fetched, "plain fetch was attempted");
        assert!(
            outcome
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("empty Data")),
            "warning={:?}",
            outcome.warning
        );
        assert!(outcome.html_fetched);
        assert!(!outcome.html_truncated);
        assert!(outcome.html_warning.is_none());
        assert!(outcome.html_fallback_used);
        assert_eq!(message.body_text.as_deref(), Some("Hello HTML & more"));
        assert_eq!(message.body_state, BODY_STATE_FULL);
        assert_eq!(
            message.body_html.as_deref(),
            Some("<html><body><p>Hello <b>HTML</b> &amp; more</p></body></html>")
        );
        assert_eq!(message.html_state, BODY_STATE_FULL);

        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("Hello HTML & more"));
        assert_eq!(stored.body_state, BODY_STATE_FULL);
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(
            stored.body_html.as_deref(),
            Some("<html><body><p>Hello <b>HTML</b> &amp; more</p></body></html>")
        );

        // 请求确实分别为 Type=1/50000 与 Type=2/500000。
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].0, "ItemOperations");
        assert_eq!(requests[1].0, "ItemOperations");
        assert!(requests[0].2 && requests[1].2);
        assert_eq!(
            request_body_type_and_truncation(&requests[0].1),
            (Some("1".to_string()), Some("50000".to_string()))
        );
        assert_eq!(
            request_body_type_and_truncation(&requests[1].1),
            (Some("2".to_string()), Some("500000".to_string()))
        );

        // search 能搜到转换后的文本，且 join 列无 off-by-one。
        let account_id = store
            .account_by_email("alice@example.com")
            .unwrap()
            .unwrap()
            .id;
        let hits = store
            .search_messages(account_id, None, false, None, "HTML")
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message.id, id);
        assert_eq!(hits[0].folder_server_id, "1");
        assert_eq!(hits[0].folder_name, "收件箱");
        assert_eq!(hits[0].message.html_state, BODY_STATE_FULL);

        // 再次读取不重复 Fetch。
        let outcome2 = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome2.fetched);
        assert!(!outcome2.html_fetched);
        assert!(!outcome2.html_fallback_used);
        assert!(outcome2.warning.is_none());
        assert!(outcome2.html_warning.is_none());
        assert_eq!(transport.requests().len(), 2);
        assert_eq!(message.body_text.as_deref(), Some("Hello HTML & more"));
    }

    #[test]
    fn existing_plain_body_does_not_trigger_html_fetch() {
        let (_db, store, folder_id) = setup("plain_exists");
        let full_id = insert_message(&store, folder_id, "1:full", BODY_STATE_FULL, Some("plain"));
        let transport = MockTransport::new(vec![]);
        let mut message = store.get_message(full_id).unwrap().unwrap();
        let outcome = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome.fetched);
        assert!(!outcome.html_fetched);
        assert!(transport.requests().is_empty());
        assert_eq!(message.body_text.as_deref(), Some("plain"));

        // partial 非空正文：会尝试 plain Fetch，但不会在仍非空时再请求 HTML。
        let part_id = insert_message(
            &store,
            folder_id,
            "1:part",
            BODY_STATE_PARTIAL,
            Some("local part"),
        );
        let missing_plain = body_with_type("1", None, None, Some("0"));
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(missing_plain),
        ))]);
        let mut message = store.get_message(part_id).unwrap().unwrap();
        let outcome = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(outcome.fetched);
        assert!(!outcome.html_fetched);
        assert!(!outcome.html_fallback_used);
        assert_eq!(transport.requests().len(), 1);
        assert_eq!(message.body_text.as_deref(), Some("local part"));
        assert_eq!(message.body_state, BODY_STATE_PARTIAL);
    }

    #[test]
    fn truncated_html_is_partial_and_never_downgrades_full_html() {
        let (_db, store, folder_id) = setup("html_truncated");
        let id = insert_message(&store, folder_id, "1:html", BODY_STATE_MISSING, None);
        let empty_plain = body_with_type("1", None, None, Some("0"));
        let truncated_html = body_with_type(
            "2",
            Some("<p>Partial <b>text</b></p>"),
            Some("1"),
            Some("500"),
        );
        let transport = MockTransport::new(vec![
            MockReply::Ok(fetch_response_body_node("1", Some(empty_plain))),
            MockReply::Ok(fetch_response_body_node("1", Some(truncated_html))),
        ]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(outcome.fetched);
        assert!(outcome.html_fetched);
        assert!(outcome.html_truncated);
        assert!(outcome.html_fallback_used);
        let warning = outcome.html_warning.expect("html truncated warning");
        assert!(warning.contains("truncated"), "warning={warning}");
        assert_eq!(message.html_state, BODY_STATE_PARTIAL);
        assert_eq!(
            message.body_html.as_deref(),
            Some("<p>Partial <b>text</b></p>")
        );
        assert_eq!(message.body_text.as_deref(), Some("Partial text"));
        assert_eq!(message.body_state, BODY_STATE_PARTIAL);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.html_state, BODY_STATE_PARTIAL);
        assert_eq!(stored.body_state, BODY_STATE_PARTIAL);

        // 已有 full HTML 时强制 Fetch 遇到截断：保留 full 与旧 HTML。
        let full_id = insert_message(&store, folder_id, "1:html-full", BODY_STATE_MISSING, None);
        store
            .update_message_html(full_id, "<p>already full</p>", BODY_STATE_FULL)
            .unwrap();
        let truncated_html = body_with_type("2", Some("<p>short</p>"), Some("1"), Some("500"));
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(truncated_html),
        ))]);
        let mut message = store.get_message(full_id).unwrap().unwrap();
        let outcome = ensure_html_body(&store, &transport, &mut message, true).unwrap();
        assert!(outcome.fetched);
        assert!(outcome.truncated);
        assert!(outcome.warning.is_some());
        assert_eq!(message.html_state, BODY_STATE_FULL);
        assert_eq!(message.body_html.as_deref(), Some("<p>already full</p>"));
        let stored = store.get_message(full_id).unwrap().unwrap();
        assert_eq!(stored.html_state, BODY_STATE_FULL);
        assert_eq!(stored.body_html.as_deref(), Some("<p>already full</p>"));
    }

    #[test]
    fn html_empty_wrong_type_and_network_error_keep_local_content() {
        let (_db, store, folder_id) = setup("html_errors");
        // 空 Data：不覆盖已有 HTML，并给出 warning。
        let id = insert_message(&store, folder_id, "1:kept-html", BODY_STATE_MISSING, None);
        store
            .update_message_html(id, "<p>kept</p>", BODY_STATE_FULL)
            .unwrap();
        let empty = body_with_type("2", Some(""), None, Some("0"));
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(empty),
        ))]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_html_body(&store, &transport, &mut message, true).unwrap();
        assert!(outcome.fetched);
        let warning = outcome.warning.expect("empty html warning");
        assert!(warning.contains("empty Data"), "warning={warning}");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>kept</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);

        // 服务器返回 Type=1：不把纯文本写入 body_html，给 warning。
        let wrong_id = insert_message(&store, folder_id, "1:wrong-type", BODY_STATE_MISSING, None);
        let wrong_type = body_with_type("1", Some("plain text body"), None, Some("15"));
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(wrong_type),
        ))]);
        let mut message = store.get_message(wrong_id).unwrap().unwrap();
        let outcome = ensure_html_body(&store, &transport, &mut message, false).unwrap();
        assert!(outcome.fetched);
        let warning = outcome.warning.expect("wrong type warning");
        assert!(warning.contains("body type 1"), "warning={warning}");
        assert_eq!(message.body_html, None);
        assert_eq!(message.html_state, BODY_STATE_MISSING);
        let stored = store.get_message(wrong_id).unwrap().unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);

        // 服务器返回无法解析的 Type=300：明确拒绝，不能当作缺失 Type 接受缓存。
        let invalid_id = insert_message(
            &store,
            folder_id,
            "1:invalid-type",
            BODY_STATE_MISSING,
            None,
        );
        let invalid_type = body_with_type("300", Some("<p>should not cache</p>"), None, Some("20"));
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(invalid_type),
        ))]);
        let mut message = store.get_message(invalid_id).unwrap().unwrap();
        let outcome = ensure_html_body(&store, &transport, &mut message, false).unwrap();
        assert!(outcome.fetched);
        let warning = outcome.warning.expect("invalid type warning");
        assert!(warning.contains("invalid body type"), "warning={warning}");
        assert!(warning.contains("300"), "warning={warning}");
        assert_eq!(message.body_html, None);
        assert_eq!(message.html_state, BODY_STATE_MISSING);
        let stored = store.get_message(invalid_id).unwrap().unwrap();
        assert_eq!(stored.body_html, None);
        assert_eq!(stored.html_state, BODY_STATE_MISSING);

        // Type 节点完全缺失：允许容忍并缓存 HTML。
        let no_type_id = insert_message(&store, folder_id, "1:no-type", BODY_STATE_MISSING, None);
        let no_type = body_node(vec![WbxmlNode::text(
            PAGE_ASB,
            "Data",
            "<p>no type html</p>",
        )]);
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(no_type),
        ))]);
        let mut message = store.get_message(no_type_id).unwrap().unwrap();
        let outcome = ensure_html_body(&store, &transport, &mut message, false).unwrap();
        assert!(outcome.fetched);
        assert!(outcome.warning.is_none(), "warning={:?}", outcome.warning);
        assert_eq!(message.body_html.as_deref(), Some("<p>no type html</p>"));
        assert_eq!(message.html_state, BODY_STATE_FULL);
        let stored = store.get_message(no_type_id).unwrap().unwrap();
        assert_eq!(stored.body_html.as_deref(), Some("<p>no type html</p>"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);

        // 网络错误：保留已有纯文本与部分 HTML，返回 warning。
        let net_id = insert_message(
            &store,
            folder_id,
            "1:net",
            BODY_STATE_FULL,
            Some("local plain body"),
        );
        store
            .update_message_html(net_id, "<p>partial html</p>", BODY_STATE_PARTIAL)
            .unwrap();
        let transport = MockTransport::new(vec![MockReply::Err("connection refused".to_string())]);
        let mut message = store.get_message(net_id).unwrap().unwrap();
        let outcome = ensure_html_read(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome.html_fetched);
        assert!(!outcome.html_truncated);
        let warning = outcome.html_warning.expect("network warning");
        assert!(warning.contains("connection refused"), "warning={warning}");
        assert_eq!(message.body_text.as_deref(), Some("local plain body"));
        assert_eq!(message.body_html.as_deref(), Some("<p>partial html</p>"));
        assert_eq!(message.html_state, BODY_STATE_PARTIAL);
        let stored = store.get_message(net_id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("local plain body"));
        assert_eq!(stored.body_html.as_deref(), Some("<p>partial html</p>"));
    }

    #[test]
    fn smime_encrypted_skips_automatic_html_fetch_and_force_does_not_cache() {
        let (_db, store, folder_id) = setup("html_smime");
        let id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:enc".to_string(),
                    subject: Some("Encrypted".to_string()),
                    body_text: None,
                    body_state: BODY_STATE_MISSING.to_string(),
                    has_attachments: true,
                    attachments: vec![crate::store::NewAttachment {
                        display_name: Some("smime.p7m".to_string()),
                        file_reference: "ref-p7m".to_string(),
                        size: Some(0),
                        is_inline: false,
                        content_id: None,
                    }],
                    ..NewMessage::default()
                },
            )
            .unwrap();
        let transport = MockTransport::new(vec![]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_html_body(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome.fetched);
        let warning = outcome.warning.expect("smime warning");
        assert!(warning.contains("S/MIME encrypted"), "warning={warning}");
        assert!(warning.contains("HTML"), "warning={warning}");
        assert_eq!(message.body_html, None);
        assert_eq!(message.html_state, BODY_STATE_MISSING);
        assert!(transport.requests().is_empty());

        // 默认读信（plain + HTML 回退）的自动路径也不请求服务器。
        let transport = MockTransport::new(vec![]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome.fetched);
        assert!(!outcome.html_fetched);
        assert!(outcome.html_warning.is_none());
        let warning = outcome.warning.expect("smime warning");
        assert!(warning.contains("S/MIME encrypted"), "warning={warning}");
        assert!(transport.requests().is_empty());

        // 强制 HTML Fetch 会请求，但响应仍提示 S/MIME 加密且不缓存。
        let html = body_with_type("2", Some("<p>encrypted?</p>"), None, Some("12"));
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_response_body_node(
            "1",
            Some(html),
        ))]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_html_body(&store, &transport, &mut message, true).unwrap();
        assert!(outcome.fetched);
        let warning = outcome.warning.expect("smime force warning");
        assert!(warning.contains("S/MIME encrypted"), "warning={warning}");
        assert_eq!(message.body_html, None);
        assert_eq!(message.html_state, BODY_STATE_MISSING);
        assert_eq!(store.get_message(id).unwrap().unwrap().body_html, None);
    }

    #[test]
    fn cached_full_html_converts_without_network_and_html_mode_refreshes() {
        let (_db, store, folder_id) = setup("html_cached");
        let id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: "1:cached".to_string(),
                    body_text: None,
                    body_state: BODY_STATE_FULL.to_string(),
                    ..NewMessage::default()
                },
            )
            .unwrap();
        store
            .update_message_html(id, "<p>Cached <b>HTML</b></p>", BODY_STATE_FULL)
            .unwrap();
        let transport = MockTransport::new(vec![]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome.fetched);
        assert!(!outcome.html_fetched);
        assert!(outcome.html_fallback_used);
        assert!(transport.requests().is_empty());
        assert_eq!(message.body_text.as_deref(), Some("Cached HTML"));
        assert_eq!(message.body_state, BODY_STATE_FULL);
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored.body_text.as_deref(), Some("Cached HTML"));
        assert_eq!(stored.html_state, BODY_STATE_FULL);

        // --html 且 html_state=full：离线不取凭据/不请求。
        let transport = MockTransport::new(vec![]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_html_read(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome.fetched);
        assert!(!outcome.html_fetched);
        assert!(transport.requests().is_empty());
        assert_eq!(
            message.body_html.as_deref(),
            Some("<p>Cached <b>HTML</b></p>")
        );

        // --html --fetch：同时强制刷新纯文本与 HTML（Type=1 然后 Type=2）。
        let plain = body_with_type("1", Some("new plain"), None, Some("9"));
        let html = body_with_type("2", Some("<p>new html</p>"), None, Some("14"));
        let transport = MockTransport::new(vec![
            MockReply::Ok(fetch_response_body_node("1", Some(plain))),
            MockReply::Ok(fetch_response_body_node("1", Some(html))),
        ]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_html_read(&store, &transport, &mut message, true).unwrap();
        assert!(outcome.fetched);
        assert!(outcome.html_fetched);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            request_body_type_and_truncation(&requests[0].1)
                .0
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            request_body_type_and_truncation(&requests[1].1)
                .0
                .as_deref(),
            Some("2")
        );
        assert_eq!(message.body_text.as_deref(), Some("new plain"));
        assert_eq!(message.body_html.as_deref(), Some("<p>new html</p>"));
        assert_eq!(message.html_state, BODY_STATE_FULL);
    }

    #[test]
    fn plain_network_error_still_attempts_html_fallback() {
        let (_db, store, folder_id) = setup("html_after_plain_err");
        let id = insert_message(&store, folder_id, "1:net-html", BODY_STATE_MISSING, None);
        let html = body_with_type("2", Some("<p>Fallback <i>works</i></p>"), None, Some("20"));
        let transport = MockTransport::new(vec![
            MockReply::Err("plain fetch failed".to_string()),
            MockReply::Ok(fetch_response_body_node("1", Some(html))),
        ]);
        let mut message = store.get_message(id).unwrap().unwrap();
        let outcome = ensure_read_body(&store, &transport, &mut message, false).unwrap();
        assert!(!outcome.fetched);
        assert!(outcome.warning.unwrap().contains("plain fetch failed"));
        assert!(outcome.html_fetched);
        assert!(outcome.html_fallback_used);
        assert_eq!(message.body_text.as_deref(), Some("Fallback works"));
        assert_eq!(message.body_state, BODY_STATE_FULL);
        assert_eq!(message.html_state, BODY_STATE_FULL);
    }
}
