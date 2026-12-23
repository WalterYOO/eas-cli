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
//! 若服务器返回 `OPAQUE`，按 UTF-8 lossy 解码。
//!
//! 附件下载（DESIGN.md §4.3 / PLAN.md P4）：
//! ```xml
//! <ItemOperations xmlns="ItemOperations">
//!   <Fetch>
//!     <Store>Mailbox</Store>
//!     <FileReference xmlns="AirSyncBase">{file_reference}</FileReference>
//!   </Fetch>
//! </ItemOperations>
//! ```
//! 响应取 `Response/Fetch/Properties/ItemOperations:Data`（base64；允许换行/空白），
//! 严格校验后解码为附件原始字节。

use crate::eas::status;
use crate::error::{Error, Result};
use crate::wbxml::tokens::{PAGE_AIRSYNC, PAGE_AIRSYNC_BASE, PAGE_ITEM_OPERATIONS};
use crate::wbxml::{decode, decode_strict, encode, WbxmlNode, WbxmlValue};

/// Fetch 正文默认截断大小（DESIGN.md §4.3）。
pub const DEFAULT_FETCH_TRUNCATION_SIZE: u32 = 50000;
/// Fetch HTML 正文默认截断大小（HTML 体积通常远大于纯文本）。
pub const DEFAULT_FETCH_HTML_TRUNCATION_SIZE: u32 = 500000;
/// `AirSyncBase:Body/Type`：纯文本。
pub const BODY_TYPE_TEXT: u8 = 1;
/// `AirSyncBase:Body/Type`：HTML。
pub const BODY_TYPE_HTML: u8 = 2;
/// `AirSyncBase:Body/Type`：完整原始 MIME（EML 导出）。
pub const BODY_TYPE_MIME: u8 = 4;
/// 取原始 MIME 时的 `BodyPreference/TruncationSize`（DESIGN.md §4.3 / §7.1）。
pub const RAW_MIME_TRUNCATION_SIZE: u32 = 10_000_000;
/// `AirSync:MIMESupport=2`：请求服务器返回原始 MIME。
pub const MIME_SUPPORT_FULL: u8 = 2;
/// P14 取回复线程头 MIME 的固定 `TruncationSize`（仅用于请求体；服务器不截断 MIME）。
pub const DEFAULT_FETCH_MIME_TRUNCATION_SIZE: u32 = 500_000;
/// P14 解码后 MIME Data 的最大字节数（64 MiB，防御性校验）。
pub const MAX_MIME_FETCH_BYTES: usize = 64 * 1024 * 1024;

/// 按指定 `AirSyncBase:BodyPreference/Type` 构造取正文的 ItemOperations Fetch 请求（WBXML bytes）。
pub fn build_fetch_body_request_with_type(
    folder_id: &str,
    server_id: &str,
    truncation_size: u32,
    body_type: u8,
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
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", body_type.to_string()),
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

/// 构造取纯文本正文全文的 ItemOperations Fetch 请求（WBXML bytes）。
pub fn build_fetch_body_request(
    folder_id: &str,
    server_id: &str,
    truncation_size: u32,
) -> Result<Vec<u8>> {
    build_fetch_body_request_with_type(folder_id, server_id, truncation_size, BODY_TYPE_TEXT)
}

/// 使用默认 `TruncationSize=50000` 构造 Fetch 正文请求。
pub fn build_fetch_body_request_default(folder_id: &str, server_id: &str) -> Result<Vec<u8>> {
    build_fetch_body_request(folder_id, server_id, DEFAULT_FETCH_TRUNCATION_SIZE)
}

/// 使用默认 HTML 截断大小构造 Fetch HTML 正文请求（`BodyPreference/Type=2`）。
pub fn build_fetch_html_body_request_default(folder_id: &str, server_id: &str) -> Result<Vec<u8>> {
    build_fetch_body_request_with_type(
        folder_id,
        server_id,
        DEFAULT_FETCH_HTML_TRUNCATION_SIZE,
        BODY_TYPE_HTML,
    )
}

/// 构造按 FileReference 取附件的 ItemOperations Fetch 请求（WBXML bytes）。
///
/// `Store` 在 ItemOperations 页，`FileReference` 在 AirSyncBase 页。
pub fn build_fetch_attachment_request(file_reference: &str) -> Result<Vec<u8>> {
    let fetch = WbxmlNode::with_children(
        PAGE_ITEM_OPERATIONS,
        "Fetch",
        vec![
            WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Store", "Mailbox"),
            WbxmlNode::text(PAGE_AIRSYNC_BASE, "FileReference", file_reference),
        ],
    );
    let root = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "ItemOperations", vec![fetch]);
    Ok(encode(&root)?)
}

/// 解析 ItemOperations Fetch 附件响应并返回解码后的附件字节。
///
/// - 顶层 `ItemOperations:Status` 必须存在且为 1；`Response/Fetch:Status` 存在时也必须为 1，
///   否则返回可读 [`Error::Protocol`]。
/// - 取 `Response/Fetch/Properties/ItemOperations:Data`；`Text` 与 `OPAQUE` 都按 base64
///   字符串处理（允许换行/空白），严格校验非法 base64。
/// - `Data` 节点缺失返回可读错误；存在但为空（或节点无内容）视为合法的 0 字节附件。
pub fn parse_fetch_attachment_response(bytes: &[u8]) -> Result<Vec<u8>> {
    use base64::Engine;

    if bytes.is_empty() {
        return Err(Error::Protocol(
            "ItemOperations Fetch attachment response is empty".to_string(),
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
    let data = properties
        .child_named(PAGE_ITEM_OPERATIONS, "Data")
        .ok_or_else(|| {
            Error::Protocol(
                "ItemOperations Fetch attachment response missing Properties/Data".to_string(),
            )
        })?;
    let encoded = match &data.value {
        WbxmlValue::Text(text) => text.clone(),
        WbxmlValue::Opaque(raw) => String::from_utf8(raw.clone()).map_err(|_| {
            Error::Protocol(
                "ItemOperations Fetch attachment Data is not valid UTF-8 base64".to_string(),
            )
        })?,
        WbxmlValue::None => String::new(),
    };
    let cleaned: String = encoded.chars().filter(|ch| !ch.is_whitespace()).collect();
    base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|err| Error::Protocol(format!("invalid base64 in attachment Data: {err}")))
}

/// ItemOperations Fetch 响应中的正文信息。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchBody {
    /// `AirSyncBase:Body/Data`：`None` 表示节点缺失，`Some("")` 表示节点存在但内容为空。
    pub data: Option<String>,
    pub truncated: bool,
    pub estimated_data_size: u32,
    /// `AirSyncBase:Body/Type` 原始文本：节点缺失为 `None`，节点存在但为空/非法时为
    /// `Some(raw)`。用于区分「缺失 Type」与「存在但无法解析」。
    pub body_type_raw: Option<String>,
    /// `AirSyncBase:Body/Type` 解析后的数值：缺失或非法时为 `None`。
    pub body_type: Option<u8>,
}

impl FetchBody {
    /// 只有非空 `Data` 且未截断才算完整正文（测试断言用）。
    #[cfg(test)]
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
    let body_type_raw = body
        .child_named(PAGE_AIRSYNC_BASE, "Type")
        .map(|node| node.text_value().unwrap_or("").trim().to_string());
    let body_type = body_type_raw
        .as_deref()
        .and_then(|text| text.parse::<u8>().ok());
    Ok(FetchBody {
        data,
        truncated,
        estimated_data_size,
        body_type_raw,
        body_type,
    })
}

/// 构造取原始 MIME 的 ItemOperations Fetch 请求（WBXML bytes，DESIGN.md §4.3 / §7.1）。
///
/// `Options` 同时携带 `AirSyncBase:BodyPreference{Type=4, TruncationSize=10000000,
/// AllOrNone=0}` 与 `AirSync:MIMESupport=2`；缺少 `MIMESupport=2` 时服务器会静默回退
/// 到 `Body.Type=1` 纯文本。
pub fn build_fetch_raw_mime_request(folder_id: &str, server_id: &str) -> Result<Vec<u8>> {
    let fetch_children = vec![
        WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Store", "Mailbox"),
        WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", folder_id),
        WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id),
        WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "Options",
            vec![
                WbxmlNode::with_children(
                    PAGE_AIRSYNC_BASE,
                    "BodyPreference",
                    vec![
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", BODY_TYPE_MIME.to_string()),
                        WbxmlNode::text(
                            PAGE_AIRSYNC_BASE,
                            "TruncationSize",
                            RAW_MIME_TRUNCATION_SIZE.to_string(),
                        ),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "AllOrNone", "0"),
                    ],
                ),
                WbxmlNode::text(PAGE_AIRSYNC, "MIMESupport", MIME_SUPPORT_FULL.to_string()),
            ],
        ),
    ];
    let fetch = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Fetch", fetch_children);
    let root = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "ItemOperations", vec![fetch]);
    Ok(encode(&root)?)
}

/// 构造 P14 取回复线程头的原始 MIME Fetch 请求（`MIMESupport=2` + `Type=4`）。
///
/// 与 P12 的 [`build_fetch_raw_mime_request`] 独立：固定使用
/// [`DEFAULT_FETCH_MIME_TRUNCATION_SIZE`]（500000），不用于普通 `sync`。
pub fn build_fetch_mime_request(folder_id: &str, server_id: &str) -> Result<Vec<u8>> {
    let fetch_children = vec![
        WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Store", "Mailbox"),
        WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", folder_id),
        WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id),
        WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "Options",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC, "MIMESupport", MIME_SUPPORT_FULL.to_string()),
                WbxmlNode::with_children(
                    PAGE_AIRSYNC_BASE,
                    "BodyPreference",
                    vec![
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", BODY_TYPE_MIME.to_string()),
                        WbxmlNode::text(
                            PAGE_AIRSYNC_BASE,
                            "TruncationSize",
                            DEFAULT_FETCH_MIME_TRUNCATION_SIZE.to_string(),
                        ),
                        WbxmlNode::text(PAGE_AIRSYNC_BASE, "AllOrNone", "0"),
                    ],
                ),
            ],
        ),
    ];
    let fetch = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Fetch", fetch_children);
    let root = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "ItemOperations", vec![fetch]);
    Ok(encode(&root)?)
}

/// 解析 P14 取回复线程头的 MIME Fetch 响应，返回原始 MIME 文本（严格 UTF-8）。
///
/// - 顶层 `ItemOperations:Status` 必须存在且为 1；`Response/Fetch:Status` 若存在必须为 1；
/// - `Properties/AirSyncBase:Body`、`Body/Type` 与 `Data` 必须存在；`Body/Type` 必须为 4；
/// - `Data` 的 `Text` 与 `Opaque` 均按严格 UTF-8 解码（非法 UTF-8 → [`Error::Protocol`]）；
/// - 长度不超过 [`MAX_MIME_FETCH_BYTES`]，且必须包含头/正文分隔（`\r\n\r\n` 或 `\n\n`）；
/// - 允许 `Truncated=1`（只取开头头块）。错误信息不含 MIME 内容或头值。
pub fn parse_fetch_mime_response(bytes: &[u8]) -> Result<String> {
    if bytes.is_empty() {
        return Err(protocol_error(
            "ItemOperations Fetch MIME response is empty",
        ));
    }
    if bytes.len() > MAX_MIME_FETCH_BYTES {
        return Err(protocol_error(format!(
            "ItemOperations Fetch MIME response exceeds maximum size of {MAX_MIME_FETCH_BYTES} bytes"
        )));
    }
    let nodes = decode_strict(bytes).map_err(|err| {
        protocol_error(format!("invalid ItemOperations WBXML MIME response: {err}"))
    })?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_ITEM_OPERATIONS && node.name == Some("ItemOperations"))
        .ok_or_else(|| protocol_error("ItemOperations response missing ItemOperations element"))?;
    let top_status_node = root
        .child_named(PAGE_ITEM_OPERATIONS, "Status")
        .ok_or_else(|| protocol_error("ItemOperations response missing Status"))?;
    let top_status_text = require_text_only(top_status_node, "ItemOperations Status")?;
    let top_status = parse_status_code(top_status_text, "ItemOperations Status")?;
    status::ensure_success("ItemOperations", top_status)?;

    let fetch = root
        .child_named(PAGE_ITEM_OPERATIONS, "Response")
        .and_then(|response| response.child_named(PAGE_ITEM_OPERATIONS, "Fetch"))
        .ok_or_else(|| protocol_error("ItemOperations response missing Response/Fetch"))?;
    if let Some(fetch_status_node) = fetch.child_named(PAGE_ITEM_OPERATIONS, "Status") {
        let fetch_status_text =
            require_text_only(fetch_status_node, "ItemOperations Fetch Status")?;
        let code = parse_status_code(fetch_status_text, "ItemOperations Fetch Status")?;
        status::ensure_success("ItemOperations Fetch", code)?;
    }
    let properties = fetch
        .child_named(PAGE_ITEM_OPERATIONS, "Properties")
        .ok_or_else(|| protocol_error("ItemOperations Fetch response missing Properties"))?;
    let body = properties
        .child_named(PAGE_AIRSYNC_BASE, "Body")
        .ok_or_else(|| protocol_error("ItemOperations Fetch response missing AirSyncBase:Body"))?;
    let type_node = body
        .child_named(PAGE_AIRSYNC_BASE, "Type")
        .ok_or_else(|| protocol_error("AirSyncBase:Body missing Type"))?;
    let type_text = require_text_only(type_node, "AirSyncBase:Body Type")?;
    let body_type = type_text.trim().parse::<u8>().map_err(|_| {
        protocol_error("AirSyncBase:Body has invalid Type (expected raw MIME Type=4)")
    })?;
    if body_type != BODY_TYPE_MIME {
        return Err(protocol_error(format!(
            "AirSyncBase:Body Type is {body_type}, expected raw MIME Type={BODY_TYPE_MIME}"
        )));
    }
    let data_node = body
        .child_named(PAGE_AIRSYNC_BASE, "Data")
        .ok_or_else(|| protocol_error("AirSyncBase:Body missing Data"))?;
    if !data_node.children.is_empty() {
        return Err(protocol_error(
            "AirSyncBase:Body Data contains child elements",
        ));
    }
    let mime = match &data_node.value {
        WbxmlValue::Text(text) => text.clone(),
        WbxmlValue::Opaque(raw) => String::from_utf8(raw.clone())
            .map_err(|_| protocol_error("AirSyncBase:Body Data is not valid UTF-8 MIME text"))?,
        WbxmlValue::None => {
            return Err(protocol_error("AirSyncBase:Body Data is empty"));
        }
    };
    if mime.is_empty() {
        return Err(protocol_error("AirSyncBase:Body Data is empty"));
    }
    if mime.len() > MAX_MIME_FETCH_BYTES {
        return Err(protocol_error(format!(
            "AirSyncBase:Body Data exceeds maximum size of {MAX_MIME_FETCH_BYTES} bytes"
        )));
    }
    if !mime.contains("\r\n\r\n") && !mime.contains("\n\n") {
        return Err(protocol_error(
            "AirSyncBase:Body Data is missing header/body separator",
        ));
    }
    Ok(mime)
}

fn protocol_error(message: impl Into<String>) -> Error {
    Error::Protocol(message.into())
}

/// 解析取原始 MIME 的 ItemOperations Fetch 响应，返回原始 RFC 822 字节。
///
/// 使用严格 WBXML 解码（`decode_strict`）：任何非法 UTF-8 的 `STR_I`、同一元素内
/// 混合 `STR_I`/`OPAQUE`、重复 `OPAQUE`、`AirSyncBase:Data` 含子元素均报协议错误。
/// 严格校验：
/// - 顶层 `ItemOperations.Status == 1`；`Response/Fetch.Status`（若存在）必须为 `1`；
/// - `Properties/AirSyncBase:Body` 存在，`Body.Type == 4`；
/// - `Data` 非空；`Text` 取原始 UTF-8 字节，`OPAQUE` 原样保留，不 trim/不归一化；
/// - `Truncated` 必须缺失，或明确为 `0`/`false`；
/// - `EstimatedDataSize` 必须存在、为合法十进制整数，且等于 `Data` 实际字节数。
///
/// 错误信息只包含结构/长度/状态上下文，不包含 MIME 内容或服务器响应片段。
pub fn parse_fetch_raw_mime_response(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.is_empty() {
        return Err(protocol_error(
            "ItemOperations Fetch raw MIME response is empty",
        ));
    }
    let nodes = decode_strict(bytes).map_err(|err| {
        protocol_error(format!(
            "invalid ItemOperations WBXML raw MIME response: {err}"
        ))
    })?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_ITEM_OPERATIONS && node.name == Some("ItemOperations"))
        .ok_or_else(|| protocol_error("ItemOperations response missing ItemOperations element"))?;

    let top_status_node = root
        .child_named(PAGE_ITEM_OPERATIONS, "Status")
        .ok_or_else(|| protocol_error("ItemOperations response missing Status"))?;
    let top_status_text = require_text_only(top_status_node, "ItemOperations Status")?;
    let top_status = parse_status_code(top_status_text, "ItemOperations Status")?;
    status::ensure_success("ItemOperations", top_status)?;

    let fetch = root
        .child_named(PAGE_ITEM_OPERATIONS, "Response")
        .and_then(|response| response.child_named(PAGE_ITEM_OPERATIONS, "Fetch"))
        .ok_or_else(|| protocol_error("ItemOperations response missing Response/Fetch"))?;

    if let Some(fetch_status_node) = fetch.child_named(PAGE_ITEM_OPERATIONS, "Status") {
        let fetch_status_text =
            require_text_only(fetch_status_node, "ItemOperations Fetch Status")?;
        let code = parse_status_code(fetch_status_text, "ItemOperations Fetch Status")?;
        status::ensure_success("ItemOperations Fetch", code)?;
    }

    let properties = fetch
        .child_named(PAGE_ITEM_OPERATIONS, "Properties")
        .ok_or_else(|| protocol_error("ItemOperations Fetch response missing Properties"))?;
    let body = properties
        .child_named(PAGE_AIRSYNC_BASE, "Body")
        .ok_or_else(|| protocol_error("ItemOperations Fetch response missing AirSyncBase:Body"))?;

    let type_node = body
        .child_named(PAGE_AIRSYNC_BASE, "Type")
        .ok_or_else(|| protocol_error("AirSyncBase:Body missing Type"))?;
    let type_text = require_text_only(type_node, "AirSyncBase:Body Type")?;
    let body_type = type_text.trim().parse::<u8>().map_err(|_| {
        protocol_error("AirSyncBase:Body has invalid Type (expected raw MIME Type=4)")
    })?;
    if body_type != BODY_TYPE_MIME {
        return Err(protocol_error(format!(
            "AirSyncBase:Body Type is {body_type}, expected raw MIME Type={BODY_TYPE_MIME}"
        )));
    }

    if let Some(node) = body.child_named(PAGE_AIRSYNC_BASE, "Truncated") {
        let value = require_text_only(node, "AirSyncBase:Body Truncated")?;
        let is_false = value.trim() == "0" || value.trim().eq_ignore_ascii_case("false");
        if !is_false {
            return Err(protocol_error(
                "AirSyncBase:Body Truncated is true or invalid (expected absent/0/false)",
            ));
        }
    }

    let estimated_node = body
        .child_named(PAGE_AIRSYNC_BASE, "EstimatedDataSize")
        .ok_or_else(|| protocol_error("AirSyncBase:Body missing EstimatedDataSize"))?;
    let estimated_text = require_text_only(estimated_node, "AirSyncBase:Body EstimatedDataSize")?;
    let estimated = parse_decimal_usize(estimated_text).ok_or_else(|| {
        protocol_error("AirSyncBase:Body EstimatedDataSize is not a valid decimal integer")
    })?;

    let data_node = body
        .child_named(PAGE_AIRSYNC_BASE, "Data")
        .ok_or_else(|| protocol_error("AirSyncBase:Body missing Data"))?;
    if !data_node.children.is_empty() {
        return Err(protocol_error(
            "AirSyncBase:Body Data contains child elements",
        ));
    }
    let data: Vec<u8> = match &data_node.value {
        WbxmlValue::Text(text) => text.as_bytes().to_vec(),
        WbxmlValue::Opaque(raw) => raw.clone(),
        WbxmlValue::None => Vec::new(),
    };
    if data.is_empty() {
        return Err(protocol_error("AirSyncBase:Body Data is empty"));
    }
    if estimated != data.len() {
        return Err(protocol_error(format!(
            "AirSyncBase:Body EstimatedDataSize {} does not match Data length {}",
            estimated,
            data.len()
        )));
    }
    Ok(data)
}

fn require_text_only<'a>(node: &'a WbxmlNode, what: &str) -> Result<&'a str> {
    if !node.children.is_empty() {
        return Err(protocol_error(format!("{what} contains child elements")));
    }
    match &node.value {
        WbxmlValue::Text(text) => Ok(text.as_str()),
        WbxmlValue::Opaque(_) => Err(protocol_error(format!("{what} is not text"))),
        WbxmlValue::None => Err(protocol_error(format!("{what} is empty"))),
    }
}

fn parse_status_code(text: &str, what: &str) -> Result<u16> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(protocol_error(format!("{what} has invalid Status value")));
    }
    trimmed
        .parse::<u16>()
        .map_err(|_| protocol_error(format!("{what} has invalid Status value")))
}

fn parse_decimal_usize(text: &str) -> Option<usize> {
    let trimmed = text.trim();
    if trimmed.is_empty() || !trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<usize>().ok()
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
    fn build_html_request_uses_body_type_2_and_html_truncation() {
        let raw = build_fetch_body_request_with_type("1", "abc", 500000, 2)
            .expect("build html fetch request");
        let nodes = crate::wbxml::decode(&raw).expect("decode html request");
        let root = &nodes[0];
        let fetch = root
            .child_named(PAGE_ITEM_OPERATIONS, "Fetch")
            .expect("Fetch");
        assert_eq!(
            fetch
                .child_named(PAGE_ITEM_OPERATIONS, "Store")
                .and_then(WbxmlNode::text_value),
            Some("Mailbox")
        );
        assert_eq!(
            fetch
                .child_named(PAGE_AIRSYNC, "CollectionId")
                .and_then(WbxmlNode::text_value),
            Some("1")
        );
        assert_eq!(
            fetch
                .child_named(PAGE_AIRSYNC, "ServerId")
                .and_then(WbxmlNode::text_value),
            Some("abc")
        );
        assert_eq!(
            fetch
                .find(PAGE_AIRSYNC_BASE, "Type")
                .and_then(WbxmlNode::text_value),
            Some("2")
        );
        assert_eq!(
            fetch
                .find(PAGE_AIRSYNC_BASE, "TruncationSize")
                .and_then(WbxmlNode::text_value),
            Some("500000")
        );
        assert_eq!(
            fetch
                .find(PAGE_AIRSYNC_BASE, "AllOrNone")
                .and_then(WbxmlNode::text_value),
            Some("0")
        );
        assert_eq!(
            build_fetch_html_body_request_default("1", "abc").expect("html default request"),
            raw
        );
        assert_eq!(DEFAULT_FETCH_HTML_TRUNCATION_SIZE, 500000);
        // Type=1 与 Type=2 的请求只在 BodyPreference/Type 文本上不同。
        let text = build_fetch_body_request("1", "abc", 500000).expect("text request");
        assert_ne!(text, raw);
    }

    #[test]
    fn parses_body_type_and_tolerates_missing_or_invalid_type() {
        let with_type = |ty: Option<&str>| {
            let mut children = Vec::new();
            if let Some(ty) = ty {
                children.push(WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", ty));
            }
            children.push(WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", "<p>hi</p>"));
            let body = WbxmlNode::with_children(PAGE_AIRSYNC_BASE, "Body", children);
            let raw = fetch_response("1", Some("1"), Some(properties_with(Some(body))));
            parse_fetch_body_response(&raw).expect("parse response")
        };

        let parsed = with_type(Some("2"));
        assert_eq!(parsed.body_type, Some(2));
        assert_eq!(parsed.body_type_raw.as_deref(), Some("2"));
        assert_eq!(parsed.data.as_deref(), Some("<p>hi</p>"));
        let plain = with_type(Some("1"));
        assert_eq!(plain.body_type, Some(1));
        assert_eq!(plain.body_type_raw.as_deref(), Some("1"));
        // 节点缺失：raw/解析值都为 None（可容忍）。
        let missing = with_type(None);
        assert_eq!(missing.body_type, None);
        assert_eq!(missing.body_type_raw, None);
        // 节点存在但非法：raw 保留原文，解析值为 None（上层需拒绝而非当作缺失）。
        for invalid in ["nope", "", "300"] {
            let parsed = with_type(Some(invalid));
            assert_eq!(parsed.body_type, None, "invalid={invalid:?}");
            assert_eq!(parsed.body_type_raw.as_deref(), Some(invalid));
        }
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

    #[test]
    fn build_attachment_request_matches_golden_bytes() {
        let expected = vec![
            0x03, 0x01, 0x6A, 0x00, // header
            0x00, 0x14, // SWITCH_PAGE ItemOperations (20)
            0x45, // ItemOperations
            0x46, // Fetch
            0x47, 0x03, b'M', b'a', b'i', b'l', b'b', b'o', b'x', 0x00,
            0x01, // Store "Mailbox"
            0x00, 0x11, // SWITCH_PAGE AirSyncBase (17)
            0x51, 0x03, b'a', b'b', b'c', b':', b'1', 0x00, 0x01, // FileReference "abc:1"
            0x01, // END Fetch
            0x01, // END ItemOperations
        ];
        assert_eq!(
            build_fetch_attachment_request("abc:1").expect("build attachment request"),
            expected
        );
    }

    #[test]
    fn parses_raw_attachment_fixture_with_wrapped_base64() {
        // 固定原始字节夹具：base64 按 8 列换行包装，内容为合成字节。
        let raw = include_bytes!("../../tests/fixtures/fetch_attachment_raw.wbxml");
        let decoded = parse_fetch_attachment_response(raw).expect("parse raw attachment fixture");
        assert_eq!(decoded, b"hello synthetic attachment\n");
    }

    #[test]
    fn parses_opaque_and_empty_attachment_data() {
        // OPAQUE 承载 base64 字符串。
        let raw = include_bytes!("../../tests/fixtures/fetch_attachment_opaque.wbxml");
        let decoded = parse_fetch_attachment_response(raw).expect("parse opaque attachment");
        assert_eq!(decoded, b"hello synthetic attachment\n");

        // 空 Data（STR_I 空串）与无内容 Data 都合法 → 0 字节。
        for data_node in [
            WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Data", ""),
            WbxmlNode::new(PAGE_ITEM_OPERATIONS, "Data"),
            WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Data", " \n\t "),
        ] {
            let properties =
                WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Properties", vec![data_node]);
            let fetch = WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "Fetch",
                vec![
                    WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
                    properties,
                ],
            );
            let root = WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "ItemOperations",
                vec![
                    WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
                    WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Response", vec![fetch]),
                ],
            );
            let raw = encode(&root).expect("encode empty data response");
            assert_eq!(
                parse_fetch_attachment_response(&raw).expect("empty data is valid"),
                Vec::<u8>::new()
            );
        }
    }

    #[test]
    fn raw_attachment_error_fixtures_return_readable_protocol_errors() {
        let raw = include_bytes!("../../tests/fixtures/fetch_attachment_status_error.wbxml");
        let err = parse_fetch_attachment_response(raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("ItemOperations"));
        assert!(message.contains('2'));

        let raw = include_bytes!("../../tests/fixtures/fetch_attachment_fetch_status_error.wbxml");
        let err = parse_fetch_attachment_response(raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("ItemOperations Fetch"));
        assert!(message.contains('9'));
        assert!(message.contains("InvalidSyncKey"));

        let raw = include_bytes!("../../tests/fixtures/fetch_attachment_invalid_base64.wbxml");
        let err = parse_fetch_attachment_response(raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("base64"));
        assert!(!message.contains("not-base64"));

        let raw = include_bytes!("../../tests/fixtures/fetch_attachment_missing_data.wbxml");
        let err = parse_fetch_attachment_response(raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Data"));
    }

    #[test]
    fn attachment_parser_rejects_malformed_wbxml_and_missing_containers() {
        assert!(matches!(
            parse_fetch_attachment_response(&[]),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            parse_fetch_attachment_response(&[0xFF]),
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
        let err = parse_fetch_attachment_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Status"));

        // 缺 Response/Fetch。
        let root = WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1")],
        );
        let raw = encode(&root).unwrap();
        let err = parse_fetch_attachment_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Fetch"));

        // Fetch 存在但缺 Properties。
        let fetch = WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "Fetch",
            vec![WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1")],
        );
        let root = WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Response", vec![fetch]),
            ],
        );
        let raw = encode(&root).unwrap();
        let err = parse_fetch_attachment_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Properties"));
    }

    fn push_utf8(out: &mut Vec<u8>, text: &str) {
        out.extend_from_slice(text.as_bytes());
    }

    fn push_str_node(out: &mut Vec<u8>, text: &str) {
        out.push(crate::wbxml::STR_I);
        push_utf8(out, text);
        out.push(0x00);
    }

    fn raw_mime_response_with_tokens(
        top_status: &str,
        fetch_status: Option<&str>,
        body_type: &str,
        truncated: Option<&str>,
        estimated: &str,
        data_tokens: &[u8],
    ) -> Vec<u8> {
        let mut out = vec![0x03, 0x01, 0x6A, 0x00, 0x00, 0x14]; // header + ItemOperations page
        out.push(0x45); // ItemOperations
        out.push(0x4D); // Status
        push_str_node(&mut out, top_status);
        out.push(0x01);
        out.push(0x4E); // Response
        out.push(0x46); // Fetch
        if let Some(status) = fetch_status {
            out.push(0x4D);
            push_str_node(&mut out, status);
            out.push(0x01);
        }
        out.push(0x4B); // Properties
        out.extend_from_slice(&[0x00, 0x11]); // AirSyncBase page
        out.push(0x4A); // Body
        out.push(0x46); // Type
        push_str_node(&mut out, body_type);
        out.push(0x01);
        out.push(0x4C); // EstimatedDataSize
        push_str_node(&mut out, estimated);
        out.push(0x01);
        if let Some(truncated) = truncated {
            out.push(0x4D); // Truncated
            push_str_node(&mut out, truncated);
            out.push(0x01);
        }
        out.push(0x4B); // Data
        out.extend_from_slice(data_tokens);
        out.push(0x01); // END Data
        out.push(0x01); // END Body
        out.push(0x01); // END Properties
        out.push(0x01); // END Fetch
        out.push(0x01); // END Response
        out.push(0x01); // END ItemOperations
        out
    }

    #[test]
    fn build_raw_mime_request_matches_golden_bytes() {
        let expected = vec![
            0x03, 0x01, 0x6A, 0x00, // header
            0x00, 0x14, // SWITCH_PAGE ItemOperations (20)
            0x45, // ItemOperations
            0x46, // Fetch
            0x47, 0x03, b'M', b'a', b'i', b'l', b'b', b'o', b'x', 0x00, 0x01, // Store Mailbox
            0x00, 0x00, // SWITCH_PAGE AirSync (0)
            0x52, 0x03, b'1', 0x00, 0x01, // CollectionId "1"
            0x4D, 0x03, b'a', b'b', b'c', 0x00, 0x01, // ServerId "abc"
            0x00, 0x14, // SWITCH_PAGE ItemOperations (20)
            0x48, // Options
            0x00, 0x11, // SWITCH_PAGE AirSyncBase (17)
            0x45, // BodyPreference
            0x46, 0x03, b'4', 0x00, 0x01, // Type "4"
            0x47, 0x03, b'1', b'0', b'0', b'0', b'0', b'0', b'0', b'0', 0x00,
            0x01, // TruncationSize 10000000
            0x48, 0x03, b'0', 0x00, 0x01, // AllOrNone "0"
            0x01, // END BodyPreference
            0x00, 0x00, // SWITCH_PAGE AirSync (0)
            0x62, 0x03, b'2', 0x00, 0x01, // MIMESupport "2"
            0x01, // END Options
            0x01, // END Fetch
            0x01, // END ItemOperations
        ];
        assert_eq!(
            build_fetch_raw_mime_request("1", "abc").expect("build raw MIME request"),
            expected
        );
    }

    #[test]
    fn parses_raw_mime_text_preserving_non_ascii_crlf_and_trailing_whitespace() {
        let mime = "Subject: 测试 ✓\r\nFrom: alice@example.com\r\n\r\nbody line  \r\n\r\n \t\r\n";
        let raw = encode(&{
            let body = WbxmlNode::with_children(
                PAGE_AIRSYNC_BASE,
                "Body",
                vec![
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "4"),
                    WbxmlNode::text(
                        PAGE_AIRSYNC_BASE,
                        "EstimatedDataSize",
                        mime.len().to_string(),
                    ),
                    WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", mime),
                ],
            );
            let properties =
                WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Properties", vec![body]);
            let fetch = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Fetch", vec![properties]);
            let response = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Response", vec![fetch]);
            WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "ItemOperations",
                vec![
                    WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
                    response,
                ],
            )
        })
        .unwrap();
        let parsed = parse_fetch_raw_mime_response(&raw).expect("parse raw MIME");
        assert_eq!(parsed, mime.as_bytes());

        // Truncated=0 / false 也接受。
        for truncated in ["0", "false", "FALSE"] {
            let raw = raw_mime_response_with_tokens(
                "1",
                Some("1"),
                "4",
                Some(truncated),
                &mime.len().to_string(),
                &{
                    let mut tokens = Vec::new();
                    push_str_node(&mut tokens, mime);
                    tokens
                },
            );
            assert_eq!(
                parse_fetch_raw_mime_response(&raw).expect("truncated false"),
                mime.as_bytes()
            );
        }
    }

    #[test]
    fn parses_raw_mime_concatenating_adjacent_str_i() {
        let mime = "Subject: x\r\n\r\nbody ✓\r\n";
        let mut tokens = Vec::new();
        push_str_node(&mut tokens, "Subject: x\r\n");
        push_str_node(&mut tokens, "\r\nbody ✓\r\n");
        let raw = raw_mime_response_with_tokens(
            "1",
            Some("1"),
            "4",
            None,
            &mime.len().to_string(),
            &tokens,
        );
        assert_eq!(
            parse_fetch_raw_mime_response(&raw).expect("concatenated STR_I"),
            mime.as_bytes()
        );
    }

    #[test]
    fn parses_raw_mime_opaque_bytes_verbatim() {
        let mime = b"Subject: opaque\r\n\r\n\xFF\xFE\x00tail\r\n".to_vec();
        let mut tokens = vec![crate::wbxml::OPAQUE];
        tokens.extend_from_slice(&crate::wbxml::writer::mb_uint(mime.len()));
        tokens.extend_from_slice(&mime);
        let raw = raw_mime_response_with_tokens(
            "1",
            Some("1"),
            "4",
            None,
            &mime.len().to_string(),
            &tokens,
        );
        assert_eq!(
            parse_fetch_raw_mime_response(&raw).expect("opaque raw MIME"),
            mime
        );
    }

    #[test]
    fn rejects_invalid_utf8_and_malformed_opaque_combinations() {
        let mime = "Subject: SENTINEL_SECRET\r\n\r\nbody";
        let estimated = mime.len().to_string();

        // 非法 UTF-8 STR_I。
        let mut bad_utf8 = Vec::new();
        bad_utf8.push(crate::wbxml::STR_I);
        bad_utf8.extend_from_slice(b"Subject: SENTINEL_SECRET\r\n\r\n");
        bad_utf8.push(0xFF);
        bad_utf8.push(0x00);
        let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, "0", &bad_utf8);
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(!err.to_string().contains("SENTINEL_SECRET"), "{err}");

        // STR_I + OPAQUE。
        let mut mixed = Vec::new();
        push_str_node(&mut mixed, mime);
        mixed.extend_from_slice(&[crate::wbxml::OPAQUE, 0x02, b'x', b'y']);
        let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, &estimated, &mixed);
        assert!(matches!(
            parse_fetch_raw_mime_response(&raw),
            Err(Error::Protocol(_))
        ));

        // OPAQUE + STR_I。
        let mut reverse = vec![crate::wbxml::OPAQUE, 0x02, b'x', b'y'];
        push_str_node(&mut reverse, mime);
        let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, &estimated, &reverse);
        assert!(matches!(
            parse_fetch_raw_mime_response(&raw),
            Err(Error::Protocol(_))
        ));

        // 重复 OPAQUE。
        let mut duplicate = vec![crate::wbxml::OPAQUE, 0x02, b'x', b'y'];
        duplicate.extend_from_slice(&[crate::wbxml::OPAQUE, 0x02, b'z', b'w']);
        let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, &estimated, &duplicate);
        assert!(matches!(
            parse_fetch_raw_mime_response(&raw),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn rejects_data_with_child_elements() {
        let mut data_tokens = Vec::new();
        data_tokens.extend_from_slice(&[0x00, 0x11]); // switch AirSyncBase
        data_tokens.push(0x46); // Type child
        push_str_node(&mut data_tokens, "4");
        data_tokens.push(0x01);
        let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, "1", &data_tokens);
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("child"), "{err}");
    }

    #[test]
    fn rejects_type_not_4_empty_data_and_missing_body_fields() {
        // Type=1 纯文本回退必须拒绝。
        let mut hello_tokens = Vec::new();
        push_str_node(&mut hello_tokens, "hello");
        let raw = raw_mime_response_with_tokens("1", Some("1"), "1", None, "5", &hello_tokens);
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Type"), "{err}");

        for bad_type in ["", "4x", "3"] {
            let mut tokens = Vec::new();
            push_str_node(&mut tokens, "hello");
            let raw = raw_mime_response_with_tokens("1", Some("1"), bad_type, None, "5", &tokens);
            assert!(matches!(
                parse_fetch_raw_mime_response(&raw),
                Err(Error::Protocol(_))
            ));
        }

        // Data 为空（STR_I 空串 / 无内容 / OPAQUE 空）。
        for tokens in [
            {
                let mut t = Vec::new();
                push_str_node(&mut t, "");
                t
            },
            Vec::new(),
            vec![crate::wbxml::OPAQUE, 0x00],
        ] {
            let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, "0", &tokens);
            let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
            assert!(matches!(err, Error::Protocol(_)));
            assert!(err.to_string().contains("Data"), "{err}");
        }

        // 缺 Type。
        let mut raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, "5", &hello_tokens);
        // 去掉 Type 节点片段：0x46 03 '4' 00 01，并重新编码 Estimated 前不变。
        let type_fragment = [0x46, 0x03, b'4', 0x00, 0x01];
        let pos = raw
            .windows(type_fragment.len())
            .position(|w| w == type_fragment)
            .unwrap();
        raw.drain(pos..pos + type_fragment.len());
        assert!(matches!(
            parse_fetch_raw_mime_response(&raw),
            Err(Error::Protocol(_))
        ));

        // 缺 Data。
        let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, "5", &[]);
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
    }

    #[test]
    fn rejects_truncated_true_empty_or_unknown_values() {
        let mime = "Subject: x\r\n\r\nbody";
        let mut tokens = Vec::new();
        push_str_node(&mut tokens, mime);
        for truncated in ["1", "true", "TRUE", "", "yes", "2"] {
            let raw = raw_mime_response_with_tokens(
                "1",
                Some("1"),
                "4",
                Some(truncated),
                &mime.len().to_string(),
                &tokens,
            );
            let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
            assert!(
                matches!(err, Error::Protocol(_)),
                "truncated={truncated:?} err={err}"
            );
            assert!(err.to_string().contains("Truncated"), "{err}");
        }
    }

    #[test]
    fn rejects_estimated_data_size_missing_invalid_or_mismatched() {
        let mime = "Subject: x\r\n\r\nbody";
        let mut tokens = Vec::new();
        push_str_node(&mut tokens, mime);

        for estimated in [
            "",
            "abc",
            "-1",
            "+17",
            "17.0",
            "0x11",
            "999999999999999999999999",
        ] {
            let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, estimated, &tokens);
            let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
            assert!(
                matches!(err, Error::Protocol(_)),
                "estimated={estimated:?} err={err}"
            );
        }
        let raw = raw_mime_response_with_tokens(
            "1",
            Some("1"),
            "4",
            None,
            &(mime.len() + 1).to_string(),
            &tokens,
        );
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("EstimatedDataSize"), "{err}");

        // 缺 EstimatedDataSize：复用 raw 构造后删掉节点片段。
        let mut raw = raw_mime_response_with_tokens(
            "1",
            Some("1"),
            "4",
            None,
            &mime.len().to_string(),
            &tokens,
        );
        let fragment: Vec<u8> = {
            let mut f = vec![0x4C];
            push_str_node(&mut f, &mime.len().to_string());
            f.push(0x01);
            f
        };
        let pos = raw
            .windows(fragment.len())
            .position(|w| w == fragment)
            .unwrap();
        raw.drain(pos..pos + fragment.len());
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("EstimatedDataSize"), "{err}");
    }

    #[test]
    fn rejects_non_success_statuses_missing_structure_and_empty_input() {
        let mime = "Subject: x\r\n\r\nbody";
        let mut tokens = Vec::new();
        push_str_node(&mut tokens, mime);
        let ok_estimated = mime.len().to_string();

        for (top, fetch) in [
            ("2", Some("1")),
            ("500", Some("1")),
            ("", Some("1")),
            ("abc", Some("1")),
            ("1", Some("2")),
            ("1", Some("")),
            ("1", Some("bad")),
        ] {
            let raw = raw_mime_response_with_tokens(top, fetch, "4", None, &ok_estimated, &tokens);
            let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
            assert!(
                matches!(err, Error::Protocol(_)),
                "top={top:?} fetch={fetch:?} err={err}"
            );
        }

        // Fetch.Status 缺失时仍可成功。
        let raw = raw_mime_response_with_tokens("1", None, "4", None, &ok_estimated, &tokens);
        assert_eq!(
            parse_fetch_raw_mime_response(&raw).expect("fetch status optional"),
            mime.as_bytes()
        );

        assert!(matches!(
            parse_fetch_raw_mime_response(&[]),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            parse_fetch_raw_mime_response(b"not wbxml"),
            Err(Error::Protocol(_))
        ));
        // 缺 Body。
        let properties = WbxmlNode::new(PAGE_ITEM_OPERATIONS, "Properties");
        let fetch = WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Fetch", vec![properties]);
        let root = WbxmlNode::with_children(
            PAGE_ITEM_OPERATIONS,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1"),
                WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Response", vec![fetch]),
            ],
        );
        let raw = encode(&root).unwrap();
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Body"), "{err}");
    }

    #[test]
    fn errors_do_not_leak_raw_mime_or_response_sentinels() {
        let sentinel = "SENTINEL_RAW_HEADER_VALUE";
        let mut tokens = Vec::new();
        push_str_node(&mut tokens, &format!("Subject: {sentinel}\r\n\r\nbody"));
        let raw = raw_mime_response_with_tokens("1", Some("1"), "1", None, "1", &tokens);
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(!err.to_string().contains(sentinel), "{err}");

        let raw = raw_mime_response_with_tokens("1", Some("1"), "4", None, "1", &tokens);
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(!err.to_string().contains(sentinel), "{err}");

        let raw = raw_mime_response_with_tokens(
            "1",
            Some("1"),
            "4",
            Some("1"),
            &sentinel.len().to_string(),
            &tokens,
        );
        let err = parse_fetch_raw_mime_response(&raw).unwrap_err();
        assert!(!err.to_string().contains(sentinel), "{err}");
    }

    #[test]
    fn raw_mime_constants_match_design() {
        assert_eq!(BODY_TYPE_MIME, 4);
        assert_eq!(RAW_MIME_TRUNCATION_SIZE, 10_000_000);
        assert_eq!(MIME_SUPPORT_FULL, 2);
        assert_eq!(DEFAULT_FETCH_MIME_TRUNCATION_SIZE, 500_000);
        assert_eq!(MAX_MIME_FETCH_BYTES, 64 * 1024 * 1024);
    }

    #[test]
    fn p14_fetch_mime_request_matches_golden_and_differs_from_p12() {
        let expected = vec![
            0x03, 0x01, 0x6A, 0x00, // header
            0x00, 0x14, // SWITCH_PAGE ItemOperations (20)
            0x45, // ItemOperations
            0x46, // Fetch
            0x47, 0x03, b'M', b'a', b'i', b'l', b'b', b'o', b'x', 0x00, 0x01, // Store Mailbox
            0x00, 0x00, // SWITCH_PAGE AirSync (0)
            0x52, 0x03, b'1', 0x00, 0x01, // CollectionId "1"
            0x4D, 0x03, b'a', b'b', b'c', 0x00, 0x01, // ServerId "abc"
            0x00, 0x14, // SWITCH_PAGE ItemOperations (20)
            0x48, // Options
            0x00, 0x00, // SWITCH_PAGE AirSync (0)
            0x62, 0x03, b'2', 0x00, 0x01, // MIMESupport "2"
            0x00, 0x11, // SWITCH_PAGE AirSyncBase (17)
            0x45, // BodyPreference
            0x46, 0x03, b'4', 0x00, 0x01, // Type "4"
            0x47, 0x03, b'5', b'0', b'0', b'0', b'0', b'0', 0x00,
            0x01, // TruncationSize 500000
            0x48, 0x03, b'0', 0x00, 0x01, // AllOrNone "0"
            0x01, // END BodyPreference
            0x01, // END Options
            0x01, // END Fetch
            0x01, // END ItemOperations
        ];
        let built = build_fetch_mime_request("1", "abc").expect("build P14 request");
        assert_eq!(built, expected);
        assert_ne!(
            built,
            build_fetch_raw_mime_request("1", "abc").expect("build P12 request")
        );
        // 严格请求结构：Options 同时含 MIMESupport=2 与 Type=4/500000/0。
        let nodes = crate::wbxml::decode(&built).expect("decode P14 request");
        let options = nodes[0]
            .find(PAGE_ITEM_OPERATIONS, "Options")
            .expect("Options");
        let names: Vec<(&str, Option<&str>)> = options
            .children
            .iter()
            .map(|node| (node.name.unwrap_or(""), node.text_value()))
            .collect();
        assert_eq!(names[0], ("MIMESupport", Some("2")));
        assert_eq!(
            options
                .find(PAGE_AIRSYNC_BASE, "TruncationSize")
                .and_then(WbxmlNode::text_value),
            Some("500000")
        );
        assert_eq!(
            options
                .find(PAGE_AIRSYNC_BASE, "Type")
                .and_then(WbxmlNode::text_value),
            Some("4")
        );
    }

    fn p14_body_response(
        top_status: &str,
        fetch_status: Option<&str>,
        body: Option<WbxmlNode>,
    ) -> Vec<u8> {
        let properties = body
            .map(|body| WbxmlNode::with_children(PAGE_ITEM_OPERATIONS, "Properties", vec![body]));
        fetch_response(top_status, fetch_status, properties)
    }

    fn p14_data_body(data: WbxmlNode) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "4"), data],
        )
    }

    #[test]
    fn parses_p14_mime_response_text_opaque_and_allows_truncated() {
        let mime = "Message-ID: <m1@example.com>\r\nSubject: 测试\r\n\r\nbody";
        for data in [
            WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", mime),
            WbxmlNode::opaque(PAGE_AIRSYNC_BASE, "Data", mime.as_bytes().to_vec()),
        ] {
            let raw = p14_body_response("1", Some("1"), Some(p14_data_body(data)));
            assert_eq!(parse_fetch_mime_response(&raw).expect("parse"), mime);
        }
        // LF-only 分隔也可；Truncated=1 允许只要头块完整。
        let lf_mime = "Message-ID: <m2@example.com>\nSubject: x\n\nbody";
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "4"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Truncated", "1"),
                WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", lf_mime),
            ],
        );
        let raw = p14_body_response("1", None, Some(body));
        assert_eq!(parse_fetch_mime_response(&raw).expect("parse"), lf_mime);
        // Body/Type 缺失必须拒绝。
        let body = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Body",
            vec![WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", mime)],
        );
        let raw = p14_body_response("1", Some("1"), Some(body));
        let err = parse_fetch_mime_response(&raw).expect_err("missing Type must be rejected");
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(err.to_string().contains("missing Type"), "{err}");
    }

    #[test]
    fn p14_mime_response_rejects_status_type_utf8_and_missing_framing() {
        let mime = "Message-ID: <m1@example.com>\r\n\r\nbody";
        let sentinel = "P14_SENTINEL_HEADER_VALUE";
        let valid_data = || WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", mime);
        let cases: Vec<Vec<u8>> = vec![
            p14_body_response("5", Some("1"), Some(p14_data_body(valid_data()))),
            p14_body_response("1", Some("5"), Some(p14_data_body(valid_data()))),
            p14_body_response(
                "1",
                Some("1"),
                Some({
                    let mut b = p14_data_body(valid_data());
                    b.children[0] = WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "1");
                    b
                }),
            ),
            p14_body_response(
                "1",
                Some("1"),
                Some({
                    let mut b = p14_data_body(valid_data());
                    b.children[0] = WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "x");
                    b
                }),
            ),
            p14_body_response(
                "1",
                Some("1"),
                Some(p14_data_body(WbxmlNode::new(PAGE_AIRSYNC_BASE, "Data"))),
            ),
            p14_body_response(
                "1",
                Some("1"),
                Some(p14_data_body(WbxmlNode::text(
                    PAGE_AIRSYNC_BASE,
                    "Data",
                    "",
                ))),
            ),
            p14_body_response(
                "1",
                Some("1"),
                Some(p14_data_body(WbxmlNode::opaque(
                    PAGE_AIRSYNC_BASE,
                    "Data",
                    vec![0xff, 0xfe],
                ))),
            ),
            p14_body_response(
                "1",
                Some("1"),
                Some(p14_data_body(WbxmlNode::text(
                    PAGE_AIRSYNC_BASE,
                    "Data",
                    "no separator",
                ))),
            ),
            p14_body_response("1", Some("1"), None),
            // 缺少 Body.Type / 顶层 Status / Response 等结构错误。
            encode_response(WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "ItemOperations",
                vec![WbxmlNode::text(PAGE_ITEM_OPERATIONS, "Status", "1")],
            )),
            encode_response(WbxmlNode::with_children(
                PAGE_ITEM_OPERATIONS,
                "ItemOperations",
                vec![],
            )),
            Vec::new(),
            b"not wbxml".to_vec(),
        ];
        for raw in cases {
            let err = parse_fetch_mime_response(&raw).expect_err("must reject");
            assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
            assert!(!err.to_string().contains(sentinel), "{err}");
            assert!(!err.to_string().contains("Message-ID"), "{err}");
            assert!(!err.to_string().contains(mime), "{err}");
        }

        // Data 带子元素 / 超长防御（构造接近上限不现实，直接检查常量与空响应错误）。
        let nested = WbxmlNode::with_children(
            PAGE_AIRSYNC_BASE,
            "Data",
            vec![WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", "4")],
        );
        let raw = p14_body_response("1", Some("1"), Some(p14_data_body(nested)));
        let err = parse_fetch_mime_response(&raw).expect_err("nested data");
        assert!(matches!(err, Error::Protocol(_)), "{err}");
    }
}
