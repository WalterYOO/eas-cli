//! ItemOperations Fetch 正文请求编码与响应解析（DESIGN.md §4.3）。
//!
//! 请求：
//! ```xml
//! <ItemOperations xmlns="ItemOperations">
//!   <Fetch>
//!     <Store>Mailbox</Store>
//!     <CollectionId xmlns="AirSync">{folder_id}</CollectionId>
//!     <ServerId xmlns="AirSync">{server_id}</ServerId>
//!     <Options>
//!       <BodyPreference xmlns="AirSyncBase">
//!         <Type>1</Type><TruncationSize>50000</TruncationSize><AllOrNone>0</AllOrNone>
//!       </BodyPreference>
//!     </Options>
//!   </Fetch>
//! </ItemOperations>
//! ```
//!
//! 响应：`ItemOperations.Status`、`Response/Fetch/Status`、
//! `Response/Fetch/Properties/AirSyncBase:Body/Data`。实测正文 `Data` 为 `STR_I` 字符串；
//! 若服务器返回 `OPAQUE`，按 UTF-8 lossy 解码。附件（`FileReference`）下载留到 P4。

use crate::eas::status;
use crate::error::{Error, Result};
use crate::wbxml::tokens::{PAGE_AIRSYNC, PAGE_AIRSYNC_BASE, PAGE_ITEM_OPERATIONS};
use crate::wbxml::{decode, encode, WbxmlNode, WbxmlValue};

/// Fetch 正文默认截断大小（DESIGN.md §4.3）。
pub const DEFAULT_FETCH_TRUNCATION_SIZE: u32 = 50000;

/// 构造取正文全文的 ItemOperations Fetch 请求（WBXML bytes）。
pub fn build_fetch_body_request(
    folder_id: &str,
    server_id: &str,
    truncation_size: u32,
) -> Result<Vec<u8>> {
    let mut options = vec![WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Store", "Mailbox")];
    options.push(WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", folder_id));
    options.push(WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id));
    options.push(WbxmlNode::with_children(
        PAGE_ITEM_OPERATIONS,
        "Options",
        vec![WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "BodyPreference",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                WbxmlNode::text(
                    PAGE_AIRSYNC_BASE,
                    "TruncationSize",
                    truncation_size.to_string(),
                ),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "AllOrNone", "0"),
            ],
        )],
    ));
    let fetch = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Fetch", options);
    let root = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "ItemOperations", vec![fetch]);
    Ok(encode(&root)?)
}

/// 使用默认 `TruncationSize=50000` 构造 Fetch 正文请求。
pub fn build_fetch_body_request_default(folder_id: &str, server_id: &str) -> Result<Vec<u8>> {
    build_fetch_body_request(folder_id, server_id, DEFAULT_FETCH_TRUNCATION_SIZE)
}

/// ItemOperations Fetch 响应中的正文信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchBody {
    /// `AirSyncBase:Body/Data`：`None` 表示节点缺失，`Some("")` 表示节点存在但内容为空。
    pub data: Option<String>,
    pub truncated: bool,
    pub estimated_data_size: u32,
}

impl FetchBody {
    /// 只有非空 `Data` 且未截断才算完整正文。
    pub fn is_complete(&self) -> bool {
        !self.truncated && self.data.as_deref().is_some_and(|text| !text.is_empty())
    }
}

/// 解析 ItemOperations Fetch 响应里的正文信息。
///
/// - 顶层 `Status` 必须存在且为 1；`Response/Fetch/Status` 存在时也必须为 1，否则返回
///   [`Error::Protocol`]（保留状态码与可读描述）。
/// - 区分 `Body/Data` 缺失（`data=None`，如 S/MIME 加密邮件）与存在但为空（`data=Some("")`）。
/// - 解析 `Truncated` 与 `EstimatedDataSize`，供上层避免把截断/空正文标记为 `full`。
/// - 非 WBXML、缺根元素/Response/Fetch/Properties/Body 均返回可读 [`Error::Protocol`]。
pub fn parse_fetch_body_response(bytes: &[u8]) -> Result<FetchBody> {
    if bytes.is_empty() {
        return Err(Error::Protocol(
            "ItemOperations Fetch response is empty".to_string(),
        ));
    }
    let nodes = decode(bytes)
        .map_err(|err| Error::Protocol(format!("invalid ItemOperations WBXML response: {err}")))?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_ITEM_OPERATIONS && node.name == Some("ItemOperations"))
        .ok_or_else(|| {
            Error::Protocol("ItemOperations response missing ItemOperations element".to_string())
        })?;

    let top_status = root
        .child_named(PAGE_ITEM_OPERATIONS, "Status")
        .and_then(WbxmlNode::text_value)
        .ok_or_else(|| Error::Protocol("ItemOperations response missing Status".to_string()))?;
    let top_status: u16 = top_status.trim().parse().map_err(|_| {
        Error::Protocol(format!(
            "ItemOperations response has invalid Status value: {:?}",
            top_status
        ))
    })?;
    status::ensure_success("ItemOperations", top_status)?;

    let fetch = root
        .child_named(PAGE_ITEM_OPERATIONS, "Response")
        .and_then(|response| response.child_named(PAGE_ITEM_OPERATIONS, "Fetch"))
        .ok_or_else(|| {
            Error::Protocol("ItemOperations response missing Response/Fetch".to_string())
        })?;

    if let Some(fetch_status) = fetch
        .child_named(PAGE_ITEM_OPERATIONS, "Status")
        .and_then(WbxmlNode::text_value)
    {
        let code: u16 = fetch_status.trim().parse().map_err(|_| {
            Error::Protocol(format!(
                "ItemOperations Fetch has invalid Status value: {:?}",
                fetch_status
            ))
        })?;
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

    let data = body
        .child_named(PAGE_AIRSYNC_BASE, "Data")
        .map(|node| match &node.value {
            WbxmlValue::Text(text) => text.clone(),
            WbxmlValue::Opaque(bytes) => String::from_utf8_lossy(bytes).into_owned(),
            WbxmlValue::None => String::new(),
        });
    let truncated = body
        .child_named(PAGE_AIRSYNC_BASE, "Truncated")
        .map(|flag| match flag.text_value().map(str::trim) {
            None | Some("") => true,
            Some(text) => match text.to_ascii_lowercase().as_str() {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => true,
            },
        })
        .unwrap_or(false);
    let estimated_data_size = body
        .child_named(PAGE_AIRSYNC_BASE, "EstimatedDataSize")
        .and_then(WbxmlNode::text_value)
        .and_then(|text| text.trim().parse::<u32>().ok())
        .unwrap_or(0);
    Ok(FetchBody {
        data,
        truncated,
        estimated_data_size,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_response(root: WbxmlNode) -> Vec<u8> {
        encode(&root).expect("encode ItemOperations response")
    }

    fn fetch_response(
        top_status: &str,
        fetch_status: Option<&str>,
        properties: Option<WbxmlNode>,
    ) -> Vec<u8> {
        let mut fetch_children = Vec::new();
        if let Some(status) = fetch_status {
            fetch_children.push(WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", status));
        }
        fetch_children.push(WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", "1"));
        fetch_children.push(WbxmlNode::text(PAGE_AIRSYNC, "ServerId", "1:abc"));
        if let Some(properties) = properties {
            fetch_children.push(properties);
        }
        let fetch = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Fetch", fetch_children);
        let response = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Response", vec![fetch]);
        let root = WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", top_status),
                response,
            ],
        );
        encode_response(root)
    }

    fn properties_with(body: Option<WbxmlNode>) -> WbxmlNode {
        let mut children = vec![WbxmlNode::text(PAGE_EMAIL_FOR_TEST, "Subject", "Test")];
        if let Some(body) = body {
            children.push(body);
        }
        WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Properties", children)
    }

    const PAGE_EMAIL_FOR_TEST: u8 = crate::wbxml::tokens::PAGE_EMAIL;

    #[test]
    fn build_request_matches_golden_bytes() {
        let expected = vec![
            0x03, 0x01, 0x6A, 0x00, // header
            0x00, 0x14, // SWITCH_PAGE ItemOperations (20)
            0x45, // ItemOperations
            0x46, // Fetch
            0x47, 0x03, b'M', b'a', b'i', b'l', b'b', b'o', b'x', 0x00,
            0x01, // Store "Mailbox"
            0x00, 0x00, // SWITCH_PAGE AirSync (0)
            0x52, 0x03, b'1', 0x00, 0x01, // CollectionId "1"
            0x4D, 0x03, b'a', b'b', b'c', 0x00, 0x01, // ServerId "abc"
            0x00, 0x14, // SWITCH_PAGE ItemOperations (20)
            0x48, // Options
            0x00, 0x11, // SWITCH_PAGE AirSyncBase (17)
            0x45, // BodyPreference
            0x46, 0x03, b'1', 0x00, 0x01, // Type "1"
            0x47, 0x03, b'5', b'0', b'0', b'0', b'0', 0x00, 0x01, // TruncationSize "50000"
            0x48, 0x03, b'0', 0x00, 0x01, // AllOrNone "0"
            0x01, // END BodyPreference
            0x01, // END Options
            0x01, // END Fetch
            0x01, // END ItemOperations
        ];
        assert_eq!(
            build_fetch_body_request("1", "abc", 50000).expect("build fetch request"),
            expected
        );
        assert_eq!(
            build_fetch_body_request_default("1", "abc").expect("build default fetch request"),
            expected
        );
    }

    #[test]
    fn parses_full_body_response() {
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "EstimatedDataSize", "11"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "full body ✓"),
            ],
        );
        let raw = fetch_response("1", Some("1"), Some(properties_with(Some(body))));
        let parsed = parse_fetch_body_response(&raw).expect("parse fetch body");
        assert_eq!(parsed.data.as_deref(), Some("full body ✓"));
        assert!(!parsed.truncated);
        assert!(parsed.is_complete());
    }

    #[test]
    fn parses_opaque_and_empty_body() {
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![WbxmlNode::opaque(
                PAGE_AIRSYNC_BASE,
                "Data",
                b"opaque".to_vec(),
            )],
        );
        let raw = fetch_response("1", Some("1"), Some(properties_with(Some(body))));
        let parsed = parse_fetch_body_response(&raw).unwrap();
        assert_eq!(parsed.data.as_deref(), Some("opaque"));
        assert!(parsed.is_complete());

        // Body 存在但没有 Data（S/MIME 空正文）→ data=None，区别于显式空 Data。
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1")],
        );
        let raw = fetch_response("1", Some("1"), Some(properties_with(Some(body))));
        let parsed = parse_fetch_body_response(&raw).unwrap();
        assert_eq!(parsed.data, None);
        assert!(!parsed.is_complete());

        // 显式空 Data → data=Some("")，同样不是完整正文。
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", ""),
            ],
        );
        let raw = fetch_response("1", Some("1"), Some(properties_with(Some(body))));
        let parsed = parse_fetch_body_response(&raw).unwrap();
        assert_eq!(parsed.data.as_deref(), Some(""));
        assert!(!parsed.is_complete());
    }

    #[test]
    fn raw_fetch_fixture_parses_full_body_metadata() {
        // 固定原始字节夹具（独立生成，不使用 Rust encoder）。
        let raw = include_bytes!("../../tests/fixtures/fetch_body_raw.wbxml");
        let parsed = parse_fetch_body_response(raw).expect("parse raw fetch fixture");
        assert_eq!(parsed.data.as_deref(), Some("Full synthetic body...."));
        assert!(!parsed.truncated);
        assert_eq!(parsed.estimated_data_size, 23);
        assert!(parsed.is_complete());
    }

    #[test]
    fn parses_truncated_flag_and_estimated_size() {
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "EstimatedDataSize", "500"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Truncated", "1"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "partial"),
            ],
        );
        let raw = fetch_response("1", Some("1"), Some(properties_with(Some(body))));
        let parsed = parse_fetch_body_response(&raw).unwrap();
        assert_eq!(parsed.data.as_deref(), Some("partial"));
        assert!(parsed.truncated);
        assert_eq!(parsed.estimated_data_size, 500);
        assert!(!parsed.is_complete());

        // Truncated 元素为空视为 true。
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "x"),
                WbxmlNode::new(PAGE_AIRSYNC_BASE, "Truncated"),
            ],
        );
        let raw = fetch_response("1", Some("1"), Some(properties_with(Some(body))));
        assert!(parse_fetch_body_response(&raw).unwrap().truncated);
    }

    #[test]
    fn non_success_status_returns_readable_errors() {
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "x")],
        );
        let raw = fetch_response("9", Some("1"), Some(properties_with(Some(body.clone()))));
        let err = parse_fetch_body_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("ItemOperations"));
        assert!(message.contains('9'));
        assert!(message.contains("InvalidSyncKey"));

        let raw = fetch_response("1", Some("4"), Some(properties_with(Some(body))));
        let err = parse_fetch_body_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("ItemOperations Fetch"));
        assert!(message.contains('4'));
        assert!(message.contains("SyncStateNotFound"));
    }

    #[test]
    fn missing_fields_and_malformed_bytes_return_protocol_errors() {
        // 非 WBXML / 空响应。
        assert!(matches!(
            parse_fetch_body_response(&[0xFF]),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            parse_fetch_body_response(&[]),
            Err(Error::Protocol(_))
        ));

        // 缺 Status。
        let root = WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "Response",
                vec![WbxmlNode::with_children(
                    PAGE_ITEM_OPERATIONS,
                    "Fetch",
                    vec![],
                )],
            )],
        );
        let raw = encode(&root).unwrap();
        let err = parse_fetch_body_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Status"));

        // 缺 Response/Fetch。
        let root = WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1")],
        );
        let raw = encode(&root).unwrap();
        assert!(matches!(
            parse_fetch_body_response(&raw),
            Err(Error::Protocol(_))
        ));

        // Fetch 存在但缺 Properties。
        let raw = fetch_response("1", Some("1"), None);
        let err = parse_fetch_body_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Properties"));

        // Properties 存在但缺 Body。
        let raw = fetch_response("1", Some("1"), Some(properties_with(None)));
        let err = parse_fetch_body_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Body"));

        // Status 非数字。
        let raw = fetch_response("oops", Some("1"), Some(properties_with(None)));
        let err = parse_fetch_body_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Status"));

        // 缺 Fetch Status 但顶层成功 → 容忍。
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "ok")],
        );
        let raw = fetch_response("1", None, Some(properties_with(Some(body))));
        assert_eq!(
            parse_fetch_body_response(&raw).unwrap().data.as_deref(),
            Some("ok")
        );
    }
}
