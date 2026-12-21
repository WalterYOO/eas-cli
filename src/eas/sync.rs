//! Sync 请求编码与响应解析（DESIGN.md §4.3 / §4.4）。
//!
//! 请求：
//! ```xml
//! <Sync xmlns="AirSync">
//!   <Collections><Collection>
//!     <SyncKey>…</SyncKey><CollectionId>…</CollectionId><WindowSize>25</WindowSize>
//!     <Options><FilterType>6</FilterType><MIMESupport>0</MIMESupport>
//!       <BodyPreference xmlns="AirSyncBase">
//!         <Type>1</Type><TruncationSize>8000</TruncationSize><AllOrNone>0</AllOrNone>
//!       </BodyPreference>
//!     </Options>
//!   </Collection></Collections>
//! </Sync>
//! ```
//!
//! 解析时兼容顶层 `Sync/Status`、`Sync/SyncKey` 与 `Collections/Collection/…` 两种位置
//! （优先 Collection 内，缺失则回退顶层）；空 body 视为无变化（`status=1`、`sync_key=None`）。
//! 非 1 的 Status 保留在 [`SyncResponse::status`] 由上层决定处理方式。

use crate::eas::models::{Attachment, Body, MailHeader, PresentFields};
use crate::eas::status;
use crate::error::{Error, Result};
use crate::wbxml::tokens::{PAGE_AIRSYNC, PAGE_AIRSYNC_BASE, PAGE_EMAIL};
use crate::wbxml::{decode, encode, WbxmlNode, WbxmlValue};

/// 默认请求的正文截断大小（DESIGN.md §4.3）。
pub const DEFAULT_TRUNCATION_SIZE: u32 = 8000;

/// Sync 请求参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRequestParams<'a> {
    pub sync_key: &'a str,
    pub collection_id: &'a str,
    pub window_size: u32,
    pub filter_type: u8,
    pub truncation_size: u32,
}

/// Sync 响应解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SyncResponse {
    /// 生效状态：优先 Collection/Status，缺失则回退顶层 Status；都缺失按成功（1）处理。
    pub status: u16,
    /// 顶层 `Sync/Status`（若存在）。
    pub top_level_status: Option<u16>,
    /// 新 SyncKey（优先 Collection 内，缺失回退顶层）。
    pub sync_key: Option<String>,
    pub collection_id: Option<String>,
    pub more_available: bool,
    /// `Commands.Add` 解析出的消息。
    pub adds: Vec<MailHeader>,
    /// `Commands.Change` 解析出的消息。
    pub changes: Vec<MailHeader>,
    /// `Commands.Delete` 的 ServerId 列表。
    pub deletes: Vec<String>,
}

impl SyncResponse {
    /// 空 body（服务器无变化时的 HTTP 200 空响应）语义：成功、无变化、无新 key。
    pub fn empty() -> Self {
        Self {
            status: status::STATUS_SUCCESS,
            ..Self::default()
        }
    }
}

/// 构造 Sync 请求的 WBXML 字节（含 4 字节文档头）。
pub fn build_request(params: &SyncRequestParams<'_>) -> Result<Vec<u8>> {
    let body_preference = WbxmlNode::with_children(
        PAGE_AIRSYNC_BASE,
        "BodyPreference",
        vec![
            WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
            WbxmlNode::text(
                PAGE_AIRSYNC_BASE,
                "TruncationSize",
                params.truncation_size.to_string(),
            ),
            WbxmlNode::text(PAGE_AIRSYNC_BASE, "AllOrNone", "0"),
        ],
    );
    let options = WbxmlNode::with_children(
        PAGE_AIRSYNC,
        "Options",
        vec![
            WbxmlNode::text(PAGE_AIRSYNC, "FilterType", params.filter_type.to_string()),
            WbxmlNode::text(PAGE_AIRSYNC, "MIMESupport", "0"),
            body_preference,
        ],
    );
    let collection = WbxmlNode::with_children(
        PAGE_AIRSYNC,
        "Collection",
        vec![
            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", params.sync_key),
            WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", params.collection_id),
            WbxmlNode::text(PAGE_AIRSYNC, "WindowSize", params.window_size.to_string()),
            options,
        ],
    );
    let root = WbxmlNode::with_children(
        PAGE_AIRSYNC,
        "Sync",
        vec![WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Collections",
            vec![collection],
        )],
    );
    Ok(encode(&root)?)
}

/// 解析 Sync 响应字节。
///
/// - 空 body → [`SyncResponse::empty`]（不当作 WBXML 错误）。
/// - 非 WBXML / 缺根元素 → 可读的 [`Error::Protocol`]。
/// - 未知节点、缺失字段、多 Collection 均不 panic（取第一个 Collection，忽略多余节点）。
pub fn parse_response(bytes: &[u8]) -> Result<SyncResponse> {
    if bytes.is_empty() {
        return Ok(SyncResponse::empty());
    }
    let nodes = decode(bytes)
        .map_err(|err| Error::Protocol(format!("invalid Sync WBXML response: {err}")))?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_AIRSYNC && node.name == Some("Sync"))
        .ok_or_else(|| Error::Protocol("Sync response missing Sync element".to_string()))?;

    let top_level_status = parse_status_node(root.child_named(PAGE_AIRSYNC, "Status"))?;
    let top_sync_key = child_text(root, PAGE_AIRSYNC, "SyncKey").map(str::to_string);
    let top_collection_id = child_text(root, PAGE_AIRSYNC, "CollectionId").map(str::to_string);
    let top_more = parse_more_available(root.child_named(PAGE_AIRSYNC, "MoreAvailable"));

    let collection = root
        .child_named(PAGE_AIRSYNC, "Collections")
        .and_then(|collections| {
            collections
                .children
                .iter()
                .find(|child| child.page == PAGE_AIRSYNC && child.name == Some("Collection"))
        });

    let collection_status = match collection {
        Some(node) => parse_status_node(node.child_named(PAGE_AIRSYNC, "Status"))?,
        None => None,
    };
    let collection_sync_key = collection
        .and_then(|node| child_text(node, PAGE_AIRSYNC, "SyncKey"))
        .map(str::to_string);
    let collection_id = collection
        .and_then(|node| child_text(node, PAGE_AIRSYNC, "CollectionId"))
        .map(str::to_string)
        .or(top_collection_id);
    let more_available = collection
        .map(|node| parse_more_available(node.child_named(PAGE_AIRSYNC, "MoreAvailable")))
        .unwrap_or(false)
        || top_more;

    let status = collection_status
        .or(top_level_status)
        .unwrap_or(status::STATUS_SUCCESS);
    let sync_key = collection_sync_key.or(top_sync_key);

    let mut response = SyncResponse {
        status,
        top_level_status,
        sync_key,
        collection_id,
        more_available,
        adds: Vec::new(),
        changes: Vec::new(),
        deletes: Vec::new(),
    };

    let commands = collection
        .and_then(|node| node.child_named(PAGE_AIRSYNC, "Commands"))
        .or_else(|| root.child_named(PAGE_AIRSYNC, "Commands"));
    if let Some(commands) = commands {
        for child in &commands.children {
            if child.page != PAGE_AIRSYNC {
                continue;
            }
            match child.name {
                Some("Add") => {
                    if let Some(message) = parse_message(child) {
                        response.adds.push(message);
                    }
                }
                Some("Change") => {
                    if let Some(message) = parse_message(child) {
                        response.changes.push(message);
                    }
                }
                Some("Delete") => {
                    if let Some(server_id) = child_text(child, PAGE_AIRSYNC, "ServerId") {
                        let trimmed = server_id.trim();
                        if !trimmed.is_empty() {
                            response.deletes.push(trimmed.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
    }

    Ok(response)
}

/// 解析 ServerId + ApplicationData；缺 ServerId 的条目跳过（返回 None）。
///
/// 同时记录 `present` 字段集合：Sync 的 `Change` 往往只返回变更字段（例如仅 `Email.Read`），
/// 不能把缺失字段当成默认值覆盖本地已有数据。`Add` 与 `Change` 由调用方分别存入
/// [`SyncResponse::adds`] / [`SyncResponse::changes`]，新行用默认值、已有行按 presence 合并。
fn parse_message(node: &WbxmlNode) -> Option<MailHeader> {
    let server_id = child_text(node, PAGE_AIRSYNC, "ServerId")?.trim();
    if server_id.is_empty() {
        return None;
    }
    let mut header = MailHeader {
        server_id: server_id.to_string(),
        importance: 1,
        present: PresentFields::none(),
        ..MailHeader::default()
    };
    let Some(app) = node.child_named(PAGE_AIRSYNC, "ApplicationData") else {
        return Some(header);
    };
    let mut present = PresentFields::none();

    if let Some(node) = app.child_named(PAGE_EMAIL, "Subject") {
        header.subject = node.text_value().map(str::to_string);
        present.subject = true;
    }
    if let Some(node) = app.child_named(PAGE_EMAIL, "From") {
        header.from = node.text_value().map(str::to_string);
        present.from = true;
    }

    let to_nodes: Vec<&WbxmlNode> = app
        .children
        .iter()
        .filter(|child| child.page == PAGE_EMAIL && child.name == Some("To"))
        .collect();
    header.to = to_nodes
        .iter()
        .filter_map(|node| node.text_value())
        .flat_map(split_address_list)
        .collect();
    present.to = !to_nodes.is_empty();
    if header.to.is_empty() {
        if let Some(display_to) = app.child_named(PAGE_EMAIL, "DisplayTo") {
            header.to = display_to
                .text_value()
                .map(parse_display_to)
                .unwrap_or_default();
            present.to = true;
        }
    }

    let cc_nodes: Vec<&WbxmlNode> = app
        .children
        .iter()
        .filter(|child| child.page == PAGE_EMAIL && child.name == Some("Cc"))
        .collect();
    header.cc = cc_nodes
        .iter()
        .filter_map(|node| node.text_value())
        .flat_map(split_address_list)
        .collect();
    present.cc = !cc_nodes.is_empty();

    if let Some(node) = app.child_named(PAGE_EMAIL, "DateReceived") {
        header.date_received = node.text_value().map(str::to_string);
        present.date_received = true;
    }
    if let Some(read) = parse_email_read(app.child_named(PAGE_EMAIL, "Read")) {
        header.read = read;
        present.read = true;
    }
    if let Some(importance) =
        child_text(app, PAGE_EMAIL, "Importance").and_then(|text| text.trim().parse::<u8>().ok())
    {
        header.importance = importance;
        present.importance = true;
    }
    if let Some(node) = app.child_named(PAGE_EMAIL, "MessageClass") {
        header.message_class = node.text_value().map(str::to_string);
        present.message_class = true;
    }

    if let Some(body_node) = app.child_named(PAGE_AIRSYNC_BASE, "Body") {
        header.body = Some(parse_body(body_node));
        present.body = true;
    }
    if let Some(attachments) = app.child_named(PAGE_AIRSYNC_BASE, "Attachments") {
        present.attachments = true;
        for child in &attachments.children {
            if child.page == PAGE_AIRSYNC_BASE && child.name == Some("Attachment") {
                if let Some(attachment) = parse_attachment(child) {
                    header.attachments.push(attachment);
                }
            }
        }
    }
    header.present = present;
    Some(header)
}

fn parse_body(node: &WbxmlNode) -> Body {
    let body_type = child_text(node, PAGE_AIRSYNC_BASE, "Type")
        .and_then(|text| text.trim().parse::<u8>().ok())
        .unwrap_or(0);
    let estimated_data_size = child_text(node, PAGE_AIRSYNC_BASE, "EstimatedDataSize")
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(0);
    let truncated = node
        .child_named(PAGE_AIRSYNC_BASE, "Truncated")
        .map(parse_flag_element)
        .unwrap_or(false);
    let data = node
        .child_named(PAGE_AIRSYNC_BASE, "Data")
        .map(node_text_or_opaque);
    Body {
        body_type,
        estimated_data_size,
        truncated,
        data,
    }
}

fn parse_attachment(node: &WbxmlNode) -> Option<Attachment> {
    let file_reference = child_text(node, PAGE_AIRSYNC_BASE, "FileReference")?.trim();
    if file_reference.is_empty() {
        return None;
    }
    Some(Attachment {
        display_name: child_text(node, PAGE_AIRSYNC_BASE, "DisplayName").map(str::to_string),
        file_reference: file_reference.to_string(),
        estimated_data_size: child_text(node, PAGE_AIRSYNC_BASE, "EstimatedDataSize")
            .and_then(|text| text.trim().parse::<u32>().ok()),
        is_inline: child_text(node, PAGE_AIRSYNC_BASE, "IsInline")
            .map(parse_flag)
            .unwrap_or(false),
        method: child_text(node, PAGE_AIRSYNC_BASE, "Method")
            .and_then(|text| text.trim().parse::<u32>().ok()),
        content_id: child_text(node, PAGE_AIRSYNC_BASE, "ContentId").map(str::to_string),
    })
}

fn child_text<'a>(node: &'a WbxmlNode, page: u8, name: &str) -> Option<&'a str> {
    node.child_named(page, name).and_then(WbxmlNode::text_value)
}

fn parse_status_node(node: Option<&WbxmlNode>) -> Result<Option<u16>> {
    let Some(node) = node else {
        return Ok(None);
    };
    let text = node.text_value().unwrap_or("").trim();
    let code = text.parse::<u16>().map_err(|_| {
        Error::Protocol(format!(
            "Sync response has invalid Status value: {:?}",
            text
        ))
    })?;
    Ok(Some(code))
}

fn node_text_or_opaque(node: &WbxmlNode) -> String {
    match &node.value {
        WbxmlValue::Text(text) => text.clone(),
        WbxmlValue::Opaque(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        WbxmlValue::None => String::new(),
    }
}

/// EAS 布尔标记：元素存在但无文本（或文本为空）视为 true；`1`/`true` 为 true，
/// `0`/`false`（大小写不敏感）为 false；未知文本按 `default` 处理。
fn parse_flag_element(node: &WbxmlNode) -> bool {
    match node.text_value().map(str::trim) {
        None | Some("") => true,
        Some(text) => parse_flag_text(text, true),
    }
}

fn parse_flag_text(text: &str, default: bool) -> bool {
    match text.trim().to_ascii_lowercase().as_str() {
        "1" | "true" => true,
        "0" | "false" => false,
        _ => default,
    }
}

/// `Email.Read`：缺失返回 None；空元素按 false；支持 1/0/true/false（大小写不敏感），
/// 无法识别的值返回 None（不覆盖已有消息的 read 状态）。
fn parse_email_read(node: Option<&WbxmlNode>) -> Option<bool> {
    let node = node?;
    match node.text_value().map(str::trim) {
        None | Some("") => Some(false),
        Some(text) => match text.to_ascii_lowercase().as_str() {
            "1" | "true" => Some(true),
            "0" | "false" => Some(false),
            _ => None,
        },
    }
}

fn parse_more_available(node: Option<&WbxmlNode>) -> bool {
    node.map(parse_flag_element).unwrap_or(false)
}

fn parse_flag(text: &str) -> bool {
    parse_flag_text(text, false)
}

/// 按逗号/分号拆分地址列表，忽略引号与尖括号内的分隔符。
fn split_address_list(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut in_angle = false;
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' if in_quotes => {
                current.push(ch);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            '"' => {
                in_quotes = !in_quotes;
                current.push(ch);
            }
            '<' if !in_quotes => {
                in_angle = true;
                current.push(ch);
            }
            '>' if !in_quotes => {
                in_angle = false;
                current.push(ch);
            }
            ',' | ';' if !in_quotes && !in_angle => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    out.push(trimmed.to_string());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_string());
    }
    out
}

/// `DisplayTo` 兜底：优先提取其中的邮箱地址；提取不到则按地址列表拆分保留显示名。
fn parse_display_to(input: &str) -> Vec<String> {
    let entries = split_address_list(input);
    let emails: Vec<String> = entries
        .iter()
        .flat_map(|entry| extract_emails(entry))
        .collect();
    if emails.is_empty() {
        entries
    } else {
        emails
    }
}

fn extract_emails(input: &str) -> Vec<String> {
    input
        .split(|ch: char| {
            ch.is_whitespace()
                || matches!(
                    ch,
                    '<' | '>' | ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']'
                )
        })
        .map(|token| token.trim_matches(|ch: char| matches!(ch, ':' | '.' | ';' | ',')))
        .filter(|token| {
            let mut parts = token.split('@');
            matches!((parts.next(), parts.next(), parts.next()), (Some(local), Some(domain), None)
                if !local.is_empty() && !domain.is_empty() && domain.contains('.'))
        })
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::status::STATUS_SUCCESS;

    fn params<'a>(sync_key: &'a str, collection_id: &'a str) -> SyncRequestParams<'a> {
        SyncRequestParams {
            sync_key,
            collection_id,
            window_size: 25,
            filter_type: 6,
            truncation_size: 8000,
        }
    }

    fn encode_response(children: Vec<WbxmlNode>) -> Vec<u8> {
        let root = WbxmlNode::with_children(PAGE_AIRSYNC, "Sync", children);
        encode(&root).expect("encode Sync response")
    }

    fn collection(children: Vec<WbxmlNode>) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Collections",
            vec![WbxmlNode::with_children(
                PAGE_AIRSYNC,
                "Collection",
                children,
            )],
        )
    }

    fn application_data(children: Vec<WbxmlNode>) -> WbxmlNode {
        WbxmlNode::with_children(PAGE_AIRSYNC, "ApplicationData", children)
    }

    fn add_entry(server_id: &str, app: Option<WbxmlNode>) -> WbxmlNode {
        let mut children = vec![WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id)];
        if let Some(app) = app {
            children.push(app);
        }
        WbxmlNode::with_children(PAGE_AIRSYNC, "Add", children)
    }

    fn change_entry(server_id: &str, app: WbxmlNode) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Change",
            vec![WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id), app],
        )
    }

    fn delete_entry(server_id: &str) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Delete",
            vec![WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id)],
        )
    }

    #[test]
    fn build_request_matches_golden_bytes() {
        let expected = vec![
            0x03, 0x01, 0x6A, 0x00, // WBXML header
            0x45, // Sync (0x05 | 0x40)
            0x5C, // Collections (0x1C | 0x40)
            0x4F, // Collection (0x0F | 0x40)
            0x4B, 0x03, b'0', 0x00, 0x01, // SyncKey "0"
            0x52, 0x03, b'1', 0x00, 0x01, // CollectionId "1"
            0x55, 0x03, b'2', b'5', 0x00, 0x01, // WindowSize "25"
            0x57, // Options
            0x58, 0x03, b'6', 0x00, 0x01, // FilterType "6"
            0x62, 0x03, b'0', 0x00, 0x01, // MIMESupport "0"
            0x00, 0x11, // SWITCH_PAGE AirSyncBase (17)
            0x45, // BodyPreference
            0x46, 0x03, b'1', 0x00, 0x01, // Type "1"
            0x47, 0x03, b'8', b'0', b'0', b'0', 0x00, 0x01, // TruncationSize "8000"
            0x48, 0x03, b'0', 0x00, 0x01, // AllOrNone "0"
            0x01, // END BodyPreference
            0x01, // END Options
            0x01, // END Collection
            0x01, // END Collections
            0x01, // END Sync
        ];
        assert_eq!(
            build_request(&params("0", "1")).expect("build Sync request"),
            expected
        );
    }

    #[test]
    fn parses_bootstrap_fixture() {
        let bytes = include_bytes!("../../tests/fixtures/sync_bootstrap.wbxml");
        let response = parse_response(bytes).expect("parse bootstrap fixture");
        assert_eq!(response.status, STATUS_SUCCESS);
        assert_eq!(response.top_level_status, None);
        assert_eq!(response.sync_key.as_deref(), Some("1"));
        assert_eq!(response.collection_id.as_deref(), Some("1"));
        assert!(!response.more_available);
        assert!(response.adds.is_empty());
        assert!(response.changes.is_empty());
        assert!(response.deletes.is_empty());
    }

    #[test]
    fn empty_body_is_no_change() {
        let response = parse_response(&[]).expect("empty response");
        assert_eq!(response.status, STATUS_SUCCESS);
        assert_eq!(response.sync_key, None);
        assert!(!response.more_available);
        assert!(response.adds.is_empty());
    }

    #[test]
    fn top_level_status_and_key_are_fallback() {
        // Collection 没有 Status/SyncKey，回退顶层。
        let raw = encode_response(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "7"),
            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "42"),
            collection(vec![WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1")]),
        ]);
        let response = parse_response(&raw).expect("parse top-level fallback");
        assert_eq!(response.status, 7);
        assert_eq!(response.top_level_status, Some(7));
        assert_eq!(response.sync_key.as_deref(), Some("42"));
        assert_eq!(response.collection_id.as_deref(), Some("1"));

        // Collection 内有值时优先 Collection。
        let raw = encode_response(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "7"),
            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "top"),
            collection(vec![
                WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "col"),
                WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1"),
            ]),
        ]);
        let response = parse_response(&raw).expect("parse collection priority");
        assert_eq!(response.status, 1);
        assert_eq!(response.top_level_status, Some(7));
        assert_eq!(response.sync_key.as_deref(), Some("col"));
    }

    #[test]
    fn non_success_status_is_preserved_not_error() {
        for code in ["3", "4", "9", "2", "7"] {
            let raw = encode_response(vec![collection(vec![
                WbxmlNode::text(PAGE_AIRSYNC, "Status", code),
                WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "0"),
                WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1"),
            ])]);
            let response = parse_response(&raw).expect("non-success status still parsed");
            assert_eq!(response.status.to_string(), code);
        }
    }

    #[test]
    fn parses_add_change_delete_with_email_body_and_attachments() {
        let app = application_data(vec![
            WbxmlNode::text(PAGE_EMAIL, "Subject", "测试邮件"),
            WbxmlNode::text(PAGE_EMAIL, "From", "Alice Example <alice@example.com>"),
            WbxmlNode::text(
                PAGE_EMAIL,
                "To",
                "\"Doe, John\" <john@example.com>, bob@example.com; carol@example.com",
            ),
            WbxmlNode::text(PAGE_EMAIL, "Cc", "dave@example.com, eve@example.com"),
            WbxmlNode::text(PAGE_EMAIL, "DateReceived", "2026-12-20T10:00:00.000Z"),
            WbxmlNode::text(PAGE_EMAIL, "Read", "1"),
            WbxmlNode::text(PAGE_EMAIL, "Importance", "2"),
            WbxmlNode::text(PAGE_EMAIL, "MessageClass", "IPM.Note"),
            WbxmlNode::with_children(
                PAGE_AIRSYNC_BASE,
                "Body",
                vec![
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "EstimatedDataSize", "120"),
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Truncated", "0"),
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "Hello body"),
                ],
            ),
            WbxmlNode::with_children(
                PAGE_AIRSYNC_BASE,
                "Attachments",
                vec![WbxmlNode::with_children(
                    PAGE_AIRSYNC_BASE,
                    "Attachment",
                    vec![
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "DisplayName", "report.pdf"),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "FileReference", "1:abc:1"),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "EstimatedDataSize", "2048"),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "IsInline", "0"),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "Method", "1"),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "ContentId", "cid-1"),
                    ],
                )],
            ),
        ]);
        let change_app = application_data(vec![
            WbxmlNode::text(PAGE_EMAIL, "Subject", "Changed"),
            WbxmlNode::text(PAGE_EMAIL, "Read", "0"),
            WbxmlNode::with_children(
                PAGE_AIRSYNC_BASE,
                "Body",
                vec![
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "EstimatedDataSize", "500"),
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Truncated", "1"),
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "partial..."),
                ],
            ),
        ]);
        let commands = WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Commands",
            vec![
                add_entry("1:abc", Some(app)),
                change_entry("1:def", change_app),
                delete_entry("1:old"),
            ],
        );
        let raw = encode_response(vec![collection(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "101"),
            WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1"),
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
            WbxmlNode::new(PAGE_AIRSYNC, "MoreAvailable"),
            commands,
        ])]);
        let response = parse_response(&raw).expect("parse commands");
        assert_eq!(response.status, 1);
        assert_eq!(response.sync_key.as_deref(), Some("101"));
        assert!(response.more_available);
        assert_eq!(response.adds.len(), 1);
        assert_eq!(response.changes.len(), 1);
        assert_eq!(response.deletes, vec!["1:old".to_string()]);

        let add = &response.adds[0];
        assert_eq!(add.server_id, "1:abc");
        assert_eq!(add.subject.as_deref(), Some("测试邮件"));
        assert_eq!(
            add.from.as_deref(),
            Some("Alice Example <alice@example.com>")
        );
        assert_eq!(
            add.to,
            vec![
                "\"Doe, John\" <john@example.com>",
                "bob@example.com",
                "carol@example.com"
            ]
        );
        assert_eq!(add.cc, vec!["dave@example.com", "eve@example.com"]);
        assert_eq!(
            add.date_received.as_deref(),
            Some("2026-12-20T10:00:00.000Z")
        );
        assert!(add.read);
        assert_eq!(add.importance, 2);
        assert_eq!(add.message_class.as_deref(), Some("IPM.Note"));
        let body = add.body.as_ref().expect("body");
        assert_eq!(body.body_type, 1);
        assert_eq!(body.estimated_data_size, 120);
        assert!(!body.truncated);
        assert_eq!(body.data.as_deref(), Some("Hello body"));
        assert_eq!(add.attachments.len(), 1);
        let att = &add.attachments[0];
        assert_eq!(att.display_name.as_deref(), Some("report.pdf"));
        assert_eq!(att.file_reference, "1:abc:1");
        assert_eq!(att.estimated_data_size, Some(2048));
        assert!(!att.is_inline);
        assert_eq!(att.method, Some(1));
        assert_eq!(att.content_id.as_deref(), Some("cid-1"));

        let change = &response.changes[0];
        assert_eq!(change.server_id, "1:def");
        assert_eq!(change.subject.as_deref(), Some("Changed"));
        assert!(!change.read);
        assert_eq!(change.importance, 1);
        let body = change.body.as_ref().unwrap();
        assert!(body.truncated);
        assert_eq!(body.data.as_deref(), Some("partial..."));

        // DisplayTo 兜底：To 缺失时从 DisplayTo 提取邮箱地址。
        let app = application_data(vec![
            WbxmlNode::text(
                PAGE_EMAIL,
                "DisplayTo",
                "Bob <bob@example.com>; carol@example.com",
            ),
            WbxmlNode::text(PAGE_EMAIL, "Subject", ""),
        ]);
        let raw = encode_response(vec![collection(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
            WbxmlNode::with_children(PAGE_AIRSYNC, "Commands", vec![add_entry("1:dt", Some(app))]),
        ])]);
        let response = parse_response(&raw).unwrap();
        assert_eq!(
            response.adds[0].to,
            vec!["bob@example.com", "carol@example.com"]
        );
        assert_eq!(response.adds[0].subject.as_deref(), Some(""));
    }

    #[test]
    fn body_data_accepts_opaque_and_missing_data() {
        let app = application_data(vec![WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                WbxmlNode::opaque(PAGE_AIRSYNC_BASE, "Data", b"opaque body".to_vec()),
            ],
        )]);
        let raw = encode_response(vec![collection(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
            WbxmlNode::with_children(PAGE_AIRSYNC, "Commands", vec![add_entry("1", Some(app))]),
        ])]);
        let response = parse_response(&raw).unwrap();
        assert_eq!(
            response.adds[0].body.as_ref().unwrap().data.as_deref(),
            Some("opaque body")
        );

        let app = application_data(vec![WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "EstimatedDataSize", "100"),
            ],
        )]);
        let raw = encode_response(vec![collection(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
            WbxmlNode::with_children(PAGE_AIRSYNC, "Commands", vec![add_entry("2", Some(app))]),
        ])]);
        let response = parse_response(&raw).unwrap();
        let body = response.adds[0].body.as_ref().unwrap();
        assert_eq!(body.data, None);
        assert_eq!(body.estimated_data_size, 100);
    }

    #[test]
    fn ignores_unknown_nodes_missing_fields_and_extra_collections() {
        let mut unknown = WbxmlNode::from_token(PAGE_EMAIL, 0x3F);
        unknown.value = WbxmlValue::Text("mystery".to_string());
        let app = application_data(vec![
            unknown,
            WbxmlNode::text(PAGE_EMAIL, "Subject", "minimal"),
            WbxmlNode::text(PAGE_EMAIL, "Importance", "not-a-number"),
            WbxmlNode::text(PAGE_EMAIL, "Read", "maybe"),
        ]);
        let commands = WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Commands",
            vec![
                add_entry("ok", Some(app)),
                add_entry("", Some(application_data(vec![]))),
                WbxmlNode::from_token(PAGE_AIRSYNC, 0x3F),
                WbxmlNode::with_children(PAGE_AIRSYNC, "Add", vec![]),
                WbxmlNode::with_children(PAGE_AIRSYNC, "Delete", vec![]),
            ],
        );
        let collections = WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Collections",
            vec![
                WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collection",
                    vec![
                        WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                        WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "5"),
                        WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1"),
                        commands,
                    ],
                ),
                WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collection",
                    vec![
                        WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                        WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "999"),
                        WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "2"),
                    ],
                ),
            ],
        );
        let raw = encode_response(vec![collections]);
        let response = parse_response(&raw).expect("robust parse");
        assert_eq!(response.sync_key.as_deref(), Some("5"));
        assert_eq!(response.collection_id.as_deref(), Some("1"));
        assert_eq!(response.adds.len(), 1);
        assert_eq!(response.adds[0].server_id, "ok");
        assert_eq!(response.adds[0].importance, 1);
        assert!(!response.adds[0].read);
        assert!(response.adds[0].body.is_none());
        assert!(response.adds[0].to.is_empty());
        assert!(response.adds[0].attachments.is_empty());
        assert!(response.deletes.is_empty());
    }

    #[test]
    fn invalid_responses_return_readable_protocol_errors() {
        let err = parse_response(&[0xFF, 0x00]).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert!(err.to_string().contains("Sync"));

        // 缺 Sync 根节点。
        let root = WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Collections",
            vec![WbxmlNode::with_children(PAGE_AIRSYNC, "Collection", vec![])],
        );
        let raw = encode(&root).unwrap();
        let err = parse_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Sync"));

        // Status 非数字。
        let raw = encode_response(vec![collection(vec![WbxmlNode::text(
            PAGE_AIRSYNC,
            "Status",
            "abc",
        )])]);
        let err = parse_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Status"));
    }

    #[test]
    fn raw_items_fixture_parses_add_change_and_presence() {
        // 固定原始字节夹具（独立生成，不走 Rust encoder），覆盖 Add/Change、
        // Email/AirSyncBase 切页、正文与附件。
        let bytes = include_bytes!("../../tests/fixtures/sync_items_raw.wbxml");
        let response = parse_response(bytes).expect("parse raw sync items fixture");
        assert_eq!(response.status, 1);
        assert_eq!(response.sync_key.as_deref(), Some("201"));
        assert_eq!(response.collection_id.as_deref(), Some("1"));
        assert_eq!(response.adds.len(), 1);
        assert_eq!(response.changes.len(), 1);

        let add = &response.adds[0];
        assert_eq!(add.server_id, "1:1001");
        assert_eq!(add.subject.as_deref(), Some("Synthetic meeting notes"));
        assert_eq!(
            add.from.as_deref(),
            Some("Alice Example <alice@example.com>")
        );
        assert_eq!(
            add.to,
            vec![
                "bob@example.com".to_string(),
                "carol@example.com".to_string()
            ]
        );
        assert_eq!(add.cc, Vec::<String>::new());
        assert_eq!(
            add.date_received.as_deref(),
            Some("2026-12-20T10:00:00.000Z")
        );
        assert!(!add.read);
        assert_eq!(add.importance, 1);
        assert_eq!(add.message_class.as_deref(), Some("IPM.Note"));
        let body = add.body.as_ref().expect("body");
        assert_eq!(body.body_type, 1);
        assert_eq!(body.estimated_data_size, 21);
        assert!(!body.truncated);
        assert_eq!(body.data.as_deref(), Some("Synthetic body text."));
        assert_eq!(add.attachments.len(), 1);
        let attachment = &add.attachments[0];
        assert_eq!(attachment.display_name.as_deref(), Some("note.txt"));
        assert_eq!(attachment.file_reference, "1:1001:0");
        assert_eq!(attachment.estimated_data_size, Some(12));
        assert!(!attachment.is_inline);
        assert_eq!(attachment.method, Some(1));
        assert_eq!(attachment.content_id.as_deref(), Some("cid-1"));
        assert!(add.present.subject);
        assert!(add.present.from);
        assert!(add.present.to);
        assert!(!add.present.cc);
        assert!(add.present.date_received);
        assert!(add.present.read);
        assert!(add.present.importance);
        assert!(add.present.message_class);
        assert!(add.present.body);
        assert!(add.present.attachments);

        let change = &response.changes[0];
        assert_eq!(change.server_id, "1:1001");
        assert!(change.read);
        assert!(change.present.read);
        assert!(!change.present.subject);
        assert!(!change.present.from);
        assert!(!change.present.to);
        assert!(!change.present.body);
        assert!(!change.present.attachments);
        assert!(change.body.is_none());
        assert!(change.attachments.is_empty());
    }

    #[test]
    fn more_available_parses_flag_text_and_empty_element() {
        let collection_with = |more: WbxmlNode| {
            encode_response(vec![collection(vec![
                WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "2"),
                more,
            ])])
        };
        assert!(
            !parse_response(&collection_with(WbxmlNode::text(
                PAGE_AIRSYNC,
                "MoreAvailable",
                "0"
            )))
            .unwrap()
            .more_available
        );
        assert!(
            !parse_response(&collection_with(WbxmlNode::text(
                PAGE_AIRSYNC,
                "MoreAvailable",
                "false"
            )))
            .unwrap()
            .more_available
        );
        assert!(
            parse_response(&collection_with(WbxmlNode::text(
                PAGE_AIRSYNC,
                "MoreAvailable",
                "1"
            )))
            .unwrap()
            .more_available
        );
        assert!(
            parse_response(&collection_with(WbxmlNode::text(
                PAGE_AIRSYNC,
                "MoreAvailable",
                "TRUE"
            )))
            .unwrap()
            .more_available
        );
        assert!(
            parse_response(&collection_with(WbxmlNode::new(
                PAGE_AIRSYNC,
                "MoreAvailable"
            )))
            .unwrap()
            .more_available
        );
    }

    #[test]
    fn email_read_accepts_bool_text_and_empty_element() {
        for (input, expected) in [
            ("1", true),
            ("true", true),
            ("TRUE", true),
            ("0", false),
            ("false", false),
            ("False", false),
        ] {
            let app = application_data(vec![WbxmlNode::text(PAGE_EMAIL, "Read", input)]);
            let raw = encode_response(vec![collection(vec![
                WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                WbxmlNode::with_children(PAGE_AIRSYNC, "Commands", vec![change_entry("1:r", app)]),
            ])]);
            let response = parse_response(&raw).unwrap();
            assert_eq!(response.changes[0].read, expected, "Read={input}");
            assert!(response.changes[0].present.read);
        }

        // 空元素按 false，且视为显式出现。
        let app = application_data(vec![WbxmlNode::new(PAGE_EMAIL, "Read")]);
        let raw = encode_response(vec![collection(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
            WbxmlNode::with_children(PAGE_AIRSYNC, "Commands", vec![change_entry("1:e", app)]),
        ])]);
        let response = parse_response(&raw).unwrap();
        assert!(!response.changes[0].read);
        assert!(response.changes[0].present.read);

        // 无法识别的值不视为显式出现（不会误覆盖已有 read）。
        let app = application_data(vec![WbxmlNode::text(PAGE_EMAIL, "Read", "maybe")]);
        let raw = encode_response(vec![collection(vec![
            WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
            WbxmlNode::with_children(PAGE_AIRSYNC, "Commands", vec![change_entry("1:x", app)]),
        ])]);
        let response = parse_response(&raw).unwrap();
        assert!(!response.changes[0].read);
        assert!(!response.changes[0].present.read);
    }

    #[test]
    fn address_splitting_handles_quotes_and_semicolons() {
        assert_eq!(
            split_address_list(
                "\"Doe, John\" <john@example.com>, bob@example.com; \"X \\\"Y\\\"\" <xy@example.com>"
            ),
            vec![
                "\"Doe, John\" <john@example.com>",
                "bob@example.com",
                "\"X \\\"Y\\\"\" <xy@example.com>"
            ]
        );
        assert!(split_address_list("  , ; ").is_empty());
        assert_eq!(
            parse_display_to("Bob <bob@example.com>; Carol"),
            vec!["bob@example.com"]
        );
        assert_eq!(parse_display_to("Bob; Carol"), vec!["Bob", "Carol"]);
    }
}
