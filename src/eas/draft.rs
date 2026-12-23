//! 草稿 Sync Add/Delete 请求编码与响应解析（DESIGN.md §4.3「草稿（P11）」/ §3.1）。
//!
//! P11a 实测结论：草稿写入只能使用 `Sync Add` + `AirSyncBase.Body{Type=4, Data=<完整 RFC822 MIME>}`；
//! 仅发 Email 字段或 Body.Type=1/2 会被服务器忽略。Sync Change 对草稿内容无效，因此编辑是
//! 替换式 `Add 新草稿 → Delete 旧草稿`。
//!
//! - [`build_add_request`]：`Sync/Collections/Collection{SyncKey, CollectionId, DeletesAsMoves=0,
//!   GetChanges=0, Commands/Add{ClientId?, ApplicationData{AirSyncBase:Body{Type=4, Data=MIME}}}}`；
//! - [`build_delete_request`]：沿用 P6 请求形态 `Commands/Delete{ServerId}`，`DeletesAsMoves=0`；
//! - [`parse_add_response`] / [`parse_delete_response`]：严格校验顶层/Collection Status 与
//!   响应 SyncKey；`Collection/Status=3`（SyncKey 失效）直接报错（调用方不得重放 Add）；
//!   逐项 `Status=1` 且 `ServerId` 非空才算成功。
//!
//! 纯函数：无 IO、无网络、无全局状态。

use crate::eas::status;
use crate::error::{Error, Result};
use crate::wbxml::tokens::{PAGE_AIRSYNC, PAGE_AIRSYNC_BASE};
use crate::wbxml::{decode, encode, WbxmlNode};

/// `AirSyncBase:Body/Type`：完整 MIME（服务器解析 Subject/To/Cc/From/正文/HTML/附件）。
pub const BODY_TYPE_MIME: u8 = 4;

/// 草稿箱同步固定 `FilterType=0`（不受 `[sync] filter_type` 影响；实测 FilterType=6 会隐藏旧草稿）。
pub const DRAFTS_FILTER_TYPE: u8 = 0;

fn ensure_non_empty(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        Err(Error::InvalidInput(format!("{field} must not be empty")))
    } else {
        Ok(())
    }
}

/// 校验草稿 MIME：非空、UTF-8、CRLF 行尾、包含头/正文分隔符 `\r\n\r\n`。
fn validate_draft_mime(mime: &[u8]) -> Result<&str> {
    if mime.is_empty() {
        return Err(Error::InvalidInput(
            "draft MIME must not be empty".to_string(),
        ));
    }
    let text = std::str::from_utf8(mime).map_err(|_| {
        Error::InvalidInput("draft MIME must be valid UTF-8/ASCII RFC 822 text".to_string())
    })?;
    if !text.contains("\r\n\r\n") {
        return Err(Error::InvalidInput(
            "draft MIME must be a complete RFC 822 message with a CRLF header/body separator"
                .to_string(),
        ));
    }
    for (index, byte) in mime.iter().enumerate() {
        if *byte == b'\n' && (index == 0 || mime[index - 1] != b'\r') {
            return Err(Error::InvalidInput(
                "draft MIME must use CRLF (bare LF is not allowed)".to_string(),
            ));
        }
        if *byte == b'\r' && mime.get(index + 1) != Some(&b'\n') {
            return Err(Error::InvalidInput(
                "draft MIME must use CRLF (bare CR is not allowed)".to_string(),
            ));
        }
    }
    Ok(text)
}

/// 构造 Sync Add 草稿请求的 WBXML 字节。
///
/// `mime` 为完整 RFC 822 MIME（CRLF 行尾），通过 `AirSyncBase:Body{Type=4, Data}` 发送；
/// `client_id` 可选（建议 UUID），响应 `Responses/Add` 会回显用于匹配。
pub fn build_add_request(
    sync_key: &str,
    collection_id: &str,
    client_id: Option<&str>,
    mime: &[u8],
) -> Result<Vec<u8>> {
    ensure_non_empty("SyncKey", sync_key)?;
    ensure_non_empty("CollectionId", collection_id)?;
    let mime_text = validate_draft_mime(mime)?;
    if let Some(client_id) = client_id {
        ensure_non_empty("ClientId", client_id)?;
    }

    let body = WbxmlNode::with_children(
        PAGE_AIRSYNC_BASE,
        "Body",
        vec![
            WbxmlNode::text(PAGE_AIRSYNC_BASE, "Type", BODY_TYPE_MIME.to_string()),
            WbxmlNode::text(PAGE_AIRSYNC_BASE, "Data", mime_text),
        ],
    );
    let application_data = WbxmlNode::with_children(PAGE_AIRSYNC, "ApplicationData", vec![body]);
    let mut add_children = Vec::new();
    if let Some(client_id) = client_id {
        add_children.push(WbxmlNode::text(PAGE_AIRSYNC, "ClientId", client_id));
    }
    add_children.push(application_data);
    let add = WbxmlNode::with_children(PAGE_AIRSYNC, "Add", add_children);

    let commands = WbxmlNode::with_children(PAGE_AIRSYNC, "Commands", vec![add]);
    let collection = WbxmlNode::with_children(
        PAGE_AIRSYNC,
        "Collection",
        vec![
            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", sync_key),
            WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", collection_id),
            WbxmlNode::text(PAGE_AIRSYNC, "DeletesAsMoves", "0"),
            WbxmlNode::text(PAGE_AIRSYNC, "GetChanges", "0"),
            commands,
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

/// 构造 Sync Delete 草稿请求的 WBXML 字节（`Commands/Delete{ServerId}`，固定 `DeletesAsMoves=0`）。
///
/// 与 P6 删除邮件共用 [`crate::eas::sync::build_delete_request`] 的请求形态：
/// `SyncKey, CollectionId, DeletesAsMoves, GetChanges=0, Commands/Delete`。
pub fn build_delete_request(
    sync_key: &str,
    collection_id: &str,
    server_id: &str,
) -> Result<Vec<u8>> {
    ensure_non_empty("ServerId", server_id)?;
    crate::eas::sync::build_delete_request(sync_key, collection_id, server_id, false)
}

/// `Responses/Add` 的逐项结果（保留原始字段，供严格校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftAddItem {
    pub client_id: Option<String>,
    /// 缺失或为空时保留 `None`，由 [`parse_add_response`] 按成功条件严格拒绝。
    pub server_id: Option<String>,
    pub status: u8,
}

/// `Responses/Delete` 的逐项结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftDeleteItem {
    pub server_id: Option<String>,
    pub status: u8,
}

/// 草稿 Add/Delete 响应的通用解析结果。
///
/// 顶层 `Status`（若存在）与 `Collection/Status` 必须为 1；成功响应必须含非空 `SyncKey`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftResponse {
    pub top_level_status: Option<u8>,
    pub collection_status: Option<u8>,
    pub sync_key: String,
    pub add_results: Vec<DraftAddItem>,
    pub delete_results: Vec<DraftDeleteItem>,
}

/// 成功的 Sync Add 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftAddOutcome {
    pub sync_key: String,
    pub client_id: Option<String>,
    pub server_id: String,
    pub status: u8,
}

/// 成功的 Sync Delete 结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftDeleteOutcome {
    pub sync_key: String,
    pub server_id: String,
    pub status: u8,
}

fn parse_u8_status(node: Option<&WbxmlNode>, context: &str) -> Result<Option<u8>> {
    let Some(node) = node else {
        return Ok(None);
    };
    let text = node.text_value().unwrap_or("").trim();
    let code = text
        .parse::<u8>()
        .map_err(|_| Error::Protocol(format!("{context} has invalid Status value: {:?}", text)))?;
    Ok(Some(code))
}

fn invalid_sync_key_error(context: &str, code: u8) -> Error {
    Error::Protocol(format!(
        "{context} failed: SyncKey is invalid or expired (Status={code}); \
         run `eas-cli sync -f 草稿箱` to refresh the SyncKey and retry"
    ))
}

fn validate_overall_status(context: &str, top: Option<u8>, collection: Option<u8>) -> Result<()> {
    if let Some(code) = top {
        if code != status::STATUS_SUCCESS as u8 {
            if status::is_sync_key_invalid(code as u16) {
                return Err(invalid_sync_key_error(context, code));
            }
            return Err(status::status_error(context, code as u16));
        }
    }
    match collection {
        Some(code) if code == status::STATUS_SUCCESS as u8 => Ok(()),
        Some(code) => {
            if status::is_sync_key_invalid(code as u16) {
                Err(invalid_sync_key_error(context, code))
            } else {
                Err(status::status_error(context, code as u16))
            }
        }
        None => Err(Error::Protocol(format!(
            "{context} response missing Collection Status"
        ))),
    }
}

fn child_text<'a>(node: &'a WbxmlNode, page: u8, name: &str) -> Option<&'a str> {
    node.child_named(page, name).and_then(WbxmlNode::text_value)
}

fn parse_response_with_context(
    bytes: &[u8],
    context: &str,
    expected_collection_id: Option<&str>,
) -> Result<DraftResponse> {
    if bytes.is_empty() {
        return Err(Error::Protocol(format!("{context} response is empty")));
    }
    let nodes = decode(bytes)
        .map_err(|err| Error::Protocol(format!("invalid {context} WBXML response: {err}")))?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_AIRSYNC && node.name == Some("Sync"))
        .ok_or_else(|| Error::Protocol(format!("{context} response missing Sync element")))?;

    let top_status = parse_u8_status(
        root.child_named(PAGE_AIRSYNC, "Status"),
        &format!("{context} response"),
    )?;
    let top_sync_key = child_text(root, PAGE_AIRSYNC, "SyncKey")
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string);

    let collections = root
        .child_named(PAGE_AIRSYNC, "Collections")
        .ok_or_else(|| {
            Error::Protocol(format!(
                "{context} response missing Collections/Collection element"
            ))
        })?;
    let collection_nodes: Vec<&WbxmlNode> = collections
        .children
        .iter()
        .filter(|child| child.page == PAGE_AIRSYNC && child.name == Some("Collection"))
        .collect();
    let collection = match collection_nodes.as_slice() {
        [] => {
            return Err(Error::Protocol(format!(
                "{context} response missing Collections/Collection element"
            )))
        }
        [collection] => *collection,
        _ => {
            return Err(Error::Protocol(format!(
                "{context} response has multiple Collection elements"
            )))
        }
    };

    let collection_id = child_text(collection, PAGE_AIRSYNC, "CollectionId")
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(expected) = expected_collection_id {
        match collection_id {
            Some(actual) if actual == expected => {}
            Some(actual) => {
                return Err(Error::Protocol(format!(
                "{context} response CollectionId mismatch: expected {expected:?}, got {actual:?}"
            )))
            }
            None => {
                return Err(Error::Protocol(format!(
                    "{context} response missing CollectionId (expected {expected:?})"
                )))
            }
        }
    }

    let collection_status = parse_u8_status(
        collection.child_named(PAGE_AIRSYNC, "Status"),
        &format!("{context} response Collection"),
    )?;
    let collection_sync_key = child_text(collection, PAGE_AIRSYNC, "SyncKey")
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string);

    // 先校验整体状态（含 Collection/Status=3 失效 SyncKey），再做其它字段解析；
    // 失效 key 必须直接报错、不得由调用方重放 Add/Delete。
    validate_overall_status(context, top_status, collection_status)?;

    let sync_key = collection_sync_key
        .or(top_sync_key)
        .ok_or_else(|| Error::Protocol(format!("{context} response missing non-empty SyncKey")))?;
    if sync_key.trim() == "0" {
        return Err(Error::Protocol(format!(
            "{context} response has invalid SyncKey 0"
        )));
    }

    let mut response = DraftResponse {
        top_level_status: top_status,
        collection_status,
        sync_key,
        add_results: Vec::new(),
        delete_results: Vec::new(),
    };

    let responses = collection
        .child_named(PAGE_AIRSYNC, "Responses")
        .or_else(|| root.child_named(PAGE_AIRSYNC, "Responses"));
    if let Some(responses) = responses {
        for child in &responses.children {
            if child.page != PAGE_AIRSYNC {
                continue;
            }
            match child.name {
                Some("Add") => {
                    let status_text =
                        child_text(child, PAGE_AIRSYNC, "Status").ok_or_else(|| {
                            Error::Protocol(format!("{context} response Add entry missing Status"))
                        })?;
                    let item_status: u8 = status_text.trim().parse().map_err(|_| {
                        Error::Protocol(format!(
                            "{context} response Add entry has invalid Status value: {:?}",
                            status_text
                        ))
                    })?;
                    let client_id = child_text(child, PAGE_AIRSYNC, "ClientId")
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    let server_id = child_text(child, PAGE_AIRSYNC, "ServerId")
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    response.add_results.push(DraftAddItem {
                        client_id,
                        server_id,
                        status: item_status,
                    });
                }
                Some("Delete") => {
                    let status_text =
                        child_text(child, PAGE_AIRSYNC, "Status").ok_or_else(|| {
                            Error::Protocol(format!(
                                "{context} response Delete entry missing Status"
                            ))
                        })?;
                    let item_status: u8 = status_text.trim().parse().map_err(|_| {
                        Error::Protocol(format!(
                            "{context} response Delete entry has invalid Status value: {:?}",
                            status_text
                        ))
                    })?;
                    let server_id = child_text(child, PAGE_AIRSYNC, "ServerId")
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string);
                    response.delete_results.push(DraftDeleteItem {
                        server_id,
                        status: item_status,
                    });
                }
                _ => {}
            }
        }
    }
    Ok(response)
}

/// 解析草稿 Sync Add/Delete 响应（通用；上下文名使用 `Sync mutation`）。
#[cfg(test)]
pub fn parse_response(bytes: &[u8]) -> Result<DraftResponse> {
    parse_response_with_context(bytes, "Sync mutation", None)
}

/// 严格解析 Sync bootstrap 响应（供草稿 SyncKey bootstrap 使用）。
///
/// 顶层/集合 Status、CollectionId、非空且非 0 的 SyncKey 均必须有效。
pub fn parse_bootstrap_response(
    bytes: &[u8],
    expected_collection_id: &str,
) -> Result<DraftResponse> {
    parse_response_with_context(
        bytes,
        "Draft SyncKey bootstrap",
        Some(expected_collection_id),
    )
}

/// 解析并校验 Sync Add 响应。
///
/// - 顶层/Collection Status 与 SyncKey 严格校验（`Collection/Status=3` 直接报错）；
/// - 给出 `expected_client_id` 时按响应回显的 `ClientId` 匹配对应 Add 项；
/// - 选中项的 `Status` 必须为 1 且 `ServerId` 非空，否则返回可读 [`Error::Protocol`]。
pub fn parse_add_response(
    bytes: &[u8],
    expected_collection_id: &str,
    expected_client_id: Option<&str>,
) -> Result<DraftAddOutcome> {
    ensure_non_empty("CollectionId", expected_collection_id)?;
    let response = parse_response_with_context(bytes, "Sync Add", Some(expected_collection_id))?;
    if response.add_results.is_empty() {
        return Err(Error::Protocol(
            "Sync Add response missing Responses/Add result".to_string(),
        ));
    }
    if response.add_results.len() > 1 {
        return Err(Error::Protocol(format!(
            "Sync Add response has duplicate Add results ({})",
            response.add_results.len()
        )));
    }
    let item = &response.add_results[0];
    if let Some(expected) = expected_client_id.filter(|value| !value.trim().is_empty()) {
        match item.client_id.as_deref() {
            Some(actual) if actual == expected => {}
            Some(actual) => {
                return Err(Error::Protocol(format!(
                    "Sync Add response ClientId mismatch: expected {expected:?}, got {actual:?}"
                )))
            }
            None => {
                return Err(Error::Protocol(format!(
                    "Sync Add response missing ClientId (expected {expected:?})"
                )))
            }
        }
    }

    if item.status != status::STATUS_SUCCESS as u8 {
        return Err(Error::Protocol(format!(
            "Sync Add failed: Status={} ({})",
            item.status,
            status::EasStatus::from_code(item.status as u16).description()
        )));
    }
    let server_id = item.server_id.clone().ok_or_else(|| {
        Error::Protocol("Sync Add response missing non-empty ServerId".to_string())
    })?;
    Ok(DraftAddOutcome {
        sync_key: response.sync_key,
        client_id: item.client_id.clone(),
        server_id,
        status: item.status,
    })
}

/// 解析并校验 Sync Delete 响应。
///
/// 逐项 `Delete` 需匹配请求的 `ServerId`，`Status=1` 且响应 `ServerId` 非空才算成功。
pub fn parse_delete_response(
    bytes: &[u8],
    expected_collection_id: &str,
    expected_server_id: &str,
) -> Result<DraftDeleteOutcome> {
    ensure_non_empty("CollectionId", expected_collection_id)?;
    ensure_non_empty("ServerId", expected_server_id)?;
    let response = parse_response_with_context(bytes, "Sync Delete", Some(expected_collection_id))?;
    if response.delete_results.is_empty() {
        return Err(Error::Protocol(format!(
            "Sync Delete response has no Delete result for ServerId {expected_server_id:?}"
        )));
    }
    if response.delete_results.len() > 1 {
        return Err(Error::Protocol(format!(
            "Sync Delete response has duplicate Delete results ({})",
            response.delete_results.len()
        )));
    }
    let item = &response.delete_results[0];
    match item.server_id.as_deref() {
        Some(actual) if actual == expected_server_id => {}
        Some(actual) => {
            return Err(Error::Protocol(format!(
                "Sync Delete response ServerId mismatch: expected {expected_server_id:?}, got {actual:?}"
            )))
        }
        None => {
            return Err(Error::Protocol(
                "Sync Delete response missing non-empty ServerId".to_string(),
            ))
        }
    }

    if item.status != status::STATUS_SUCCESS as u8 {
        return Err(Error::Protocol(format!(
            "Sync Delete failed: Status={} ({})",
            item.status,
            status::EasStatus::from_code(item.status as u16).description()
        )));
    }
    let server_id = item.server_id.clone().ok_or_else(|| {
        Error::Protocol("Sync Delete response missing non-empty ServerId".to_string())
    })?;
    Ok(DraftDeleteOutcome {
        sync_key: response.sync_key,
        server_id,
        status: item.status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wbxml::tokens::PAGE_EMAIL;

    const ADD_REQUEST_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_add_request.wbxml");
    const DELETE_REQUEST_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_delete_request.wbxml");
    const ADD_RESPONSE_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_add_response.wbxml");
    const ADD_RESPONSE_NO_CLIENT_ID_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_add_response_no_client_id.wbxml");
    const ADD_RESPONSE_FAILED_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_add_response_failed.wbxml");
    const ADD_RESPONSE_MISSING_SERVER_ID_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_add_response_missing_server_id.wbxml");
    const STATUS3_RESPONSE_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_collection_status3_response.wbxml");
    const DELETE_RESPONSE_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_delete_response.wbxml");
    const DELETE_RESPONSE_FAILED_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_delete_response_failed.wbxml");
    const DELETE_RESPONSE_MISSING_SERVER_ID_FIXTURE: &[u8] =
        include_bytes!("../../tests/fixtures/draft_delete_response_missing_server_id.wbxml");

    const CLIENT_ID: &str = "00000000-0000-4000-8000-000000000001";
    const SAMPLE_MIME: &str =
        "From: alice@example.com\r\nTo: bob@example.com\r\nSubject: hi\r\n\r\nhello\r\n";

    #[test]
    fn build_add_request_matches_golden_fixture() {
        let request = build_add_request("101", "2", Some(CLIENT_ID), SAMPLE_MIME.as_bytes())
            .expect("build add request");
        assert_eq!(request, ADD_REQUEST_FIXTURE);
    }

    #[test]
    fn build_add_request_without_client_id_omits_client_id() {
        let request = build_add_request("101", "2", None, SAMPLE_MIME.as_bytes())
            .expect("build add request without client id");
        let nodes = decode(&request).expect("decode request");
        let encoded_text = String::from_utf8_lossy(&request);
        assert!(!encoded_text.contains(CLIENT_ID));
        fn contains_client_id(node: &crate::wbxml::WbxmlNode) -> bool {
            node.page == PAGE_AIRSYNC && node.name == Some("ClientId")
                || node.children.iter().any(contains_client_id)
        }
        assert!(!nodes.iter().any(contains_client_id));
        // 仍包含 Body Type=4 与 MIME Data。
        fn find_body(node: &crate::wbxml::WbxmlNode) -> Option<&crate::wbxml::WbxmlNode> {
            if node.page == PAGE_AIRSYNC_BASE && node.name == Some("Body") {
                return Some(node);
            }
            node.children.iter().find_map(find_body)
        }
        let body = nodes.iter().find_map(find_body).expect("Body node");
        assert_eq!(
            body.child_named(PAGE_AIRSYNC_BASE, "Type")
                .and_then(|n| n.text_value()),
            Some("4")
        );
        assert_eq!(
            body.child_named(PAGE_AIRSYNC_BASE, "Data")
                .and_then(|n| n.text_value()),
            Some(SAMPLE_MIME)
        );
    }

    #[test]
    fn build_add_request_rejects_invalid_fields_and_mime() {
        assert!(matches!(
            build_add_request("", "2", None, SAMPLE_MIME.as_bytes()).unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            build_add_request("1", " ", None, SAMPLE_MIME.as_bytes()).unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            build_add_request("1", "2", Some(""), SAMPLE_MIME.as_bytes()).unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            build_add_request("1", "2", None, b"").unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            build_add_request("1", "2", None, b"Subject: hi\r\nbody").unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(
            matches!(
                build_add_request("1", "2", None, b"Subject: hi\n\nbody\n").unwrap_err(),
                Error::InvalidInput(_)
            ),
            "bare LF MIME must be rejected"
        );
    }

    #[test]
    fn build_delete_request_matches_golden_fixture_and_uses_deletes_as_moves_zero() {
        let request = build_delete_request("101", "2", "2:old").expect("build delete request");
        assert_eq!(request, DELETE_REQUEST_FIXTURE);
        let nodes = decode(&request).expect("decode delete request");
        let root = &nodes[0];
        let node = root
            .child_named(PAGE_AIRSYNC, "Collections")
            .and_then(|c| c.child_named(PAGE_AIRSYNC, "Collection"))
            .expect("Collection");
        assert_eq!(
            node.child_named(PAGE_AIRSYNC, "DeletesAsMoves")
                .and_then(|n| n.text_value()),
            Some("0")
        );
        let delete = node
            .child_named(PAGE_AIRSYNC, "Commands")
            .and_then(|c| c.child_named(PAGE_AIRSYNC, "Delete"))
            .expect("Delete command");
        assert_eq!(
            delete
                .child_named(PAGE_AIRSYNC, "ServerId")
                .and_then(|n| n.text_value()),
            Some("2:old")
        );
    }

    #[test]
    fn build_delete_request_rejects_empty_fields() {
        assert!(matches!(
            build_delete_request("", "2", "2:old").unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            build_delete_request("1", "", "2:old").unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            build_delete_request("1", "2", "  ").unwrap_err(),
            Error::InvalidInput(_)
        ));
    }

    #[test]
    fn parse_add_response_success_with_client_id_echo() {
        let outcome =
            parse_add_response(ADD_RESPONSE_FIXTURE, "2", Some(CLIENT_ID)).expect("add ok");
        assert_eq!(
            outcome,
            DraftAddOutcome {
                sync_key: "101".to_string(),
                client_id: Some(CLIENT_ID.to_string()),
                server_id: "2:new".to_string(),
                status: 1,
            }
        );
    }

    #[test]
    fn parse_add_response_success_without_client_id() {
        let outcome =
            parse_add_response(ADD_RESPONSE_NO_CLIENT_ID_FIXTURE, "2", None).expect("add ok");
        assert_eq!(outcome.server_id, "2:new2");
        assert_eq!(outcome.sync_key, "102");
        assert_eq!(outcome.client_id, None);

        let err = parse_add_response(ADD_RESPONSE_NO_CLIENT_ID_FIXTURE, "2", Some(CLIENT_ID))
            .expect_err("expected ClientId match required");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("ClientId"), "{err}");
    }

    #[test]
    fn parse_add_response_failed_item_status_is_error() {
        let err = parse_add_response(ADD_RESPONSE_FAILED_FIXTURE, "2", Some(CLIENT_ID))
            .expect_err("failed add must error");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Status=5"), "{err}");
        let fixture_text = String::from_utf8_lossy(ADD_RESPONSE_FAILED_FIXTURE);
        assert!(
            fixture_text.contains("SYNTHETIC-SECRET-DRAFT-ERROR"),
            "failed fixture must carry a synthetic sensitive marker"
        );
        assert!(
            !err.to_string().contains("SYNTHETIC-SECRET-DRAFT-ERROR"),
            "error must not leak ignored Email Subject: {err}"
        );
        assert!(
            !err.to_string().contains("hello"),
            "error must not leak body"
        );
    }

    #[test]
    fn parse_add_response_missing_server_id_is_error() {
        let err = parse_add_response(ADD_RESPONSE_MISSING_SERVER_ID_FIXTURE, "2", Some(CLIENT_ID))
            .expect_err("missing ServerId must error");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("ServerId"), "{err}");
    }

    #[test]
    fn parse_collection_status_3_reports_invalid_sync_key() {
        let err = parse_add_response(STATUS3_RESPONSE_FIXTURE, "2", Some(CLIENT_ID))
            .expect_err("status 3 must error");
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("SyncKey"), "{message}");
        assert!(message.contains("Status=3"), "{message}");
        assert!(message.contains("sync -f"), "{message}");
    }

    #[test]
    fn parse_delete_response_success_and_failures() {
        let outcome =
            parse_delete_response(DELETE_RESPONSE_FIXTURE, "2", "2:old").expect("delete ok");
        assert_eq!(
            outcome,
            DraftDeleteOutcome {
                sync_key: "101".to_string(),
                server_id: "2:old".to_string(),
                status: 1,
            }
        );

        let err = parse_delete_response(DELETE_RESPONSE_FAILED_FIXTURE, "2", "2:old")
            .expect_err("delete failed status");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Status=2"), "{err}");

        let err = parse_delete_response(DELETE_RESPONSE_MISSING_SERVER_ID_FIXTURE, "2", "2:old")
            .expect_err("missing server id");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("ServerId"), "{err}");

        let err = parse_delete_response(DELETE_RESPONSE_FIXTURE, "2", "2:other")
            .expect_err("server id mismatch");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("2:other"), "{err}");
    }

    #[test]
    fn parse_response_validates_top_level_status_and_sync_key_strictly() {
        let wrong_root = WbxmlNode::with_children(PAGE_EMAIL, "Subject", vec![]);
        let err = parse_response(&encode(&wrong_root).unwrap()).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));

        let top_status = WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Sync",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC, "Status", "2"),
                WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collections",
                    vec![WbxmlNode::with_children(
                        PAGE_AIRSYNC,
                        "Collection",
                        vec![
                            WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "100"),
                            WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                        ],
                    )],
                ),
            ],
        );
        let err = parse_response(&encode(&top_status).unwrap()).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Status=2"), "{err}");

        let missing_key = WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AIRSYNC,
                "Collections",
                vec![WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collection",
                    vec![WbxmlNode::text(PAGE_AIRSYNC, "Status", "1")],
                )],
            )],
        );
        let err = parse_response(&encode(&missing_key).unwrap()).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("SyncKey"), "{err}");

        let missing_collection_status = WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AIRSYNC,
                "Collections",
                vec![WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collection",
                    vec![WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "1")],
                )],
            )],
        );
        let err = parse_response(&encode(&missing_collection_status).unwrap()).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Collection Status"), "{err}");
    }

    #[test]
    fn parse_response_tolerates_missing_responses_for_common_shape() {
        let bytes = encode(&WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AIRSYNC,
                "Collections",
                vec![WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Collection",
                    vec![
                        WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", "7"),
                        WbxmlNode::text(PAGE_AIRSYNC, "Status", "1"),
                    ],
                )],
            )],
        ))
        .unwrap();
        let response = parse_response(&bytes).expect("parse empty Responses");
        assert_eq!(response.sync_key, "7");
        assert!(response.add_results.is_empty());
        assert!(response.delete_results.is_empty());
    }

    fn sync_response_with(
        top_status: Option<&str>,
        collection: Option<WbxmlNode>,
        extra_collections: Vec<WbxmlNode>,
    ) -> Vec<u8> {
        let mut collection_nodes = Vec::new();
        if let Some(collection) = collection {
            collection_nodes.push(collection);
        }
        collection_nodes.extend(extra_collections);
        let collections = WbxmlNode::with_children(PAGE_AIRSYNC, "Collections", collection_nodes);
        let mut root_children = Vec::new();
        if let Some(status) = top_status {
            root_children.push(WbxmlNode::text(PAGE_AIRSYNC, "Status", status));
        }
        root_children.push(collections);
        encode(&WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Sync",
            root_children,
        ))
        .unwrap()
    }

    fn collection_node(
        sync_key: Option<&str>,
        collection_id: Option<&str>,
        status: Option<&str>,
        responses: Option<WbxmlNode>,
    ) -> WbxmlNode {
        let mut children = Vec::new();
        if let Some(key) = sync_key {
            children.push(WbxmlNode::text(PAGE_AIRSYNC, "SyncKey", key));
        }
        if let Some(id) = collection_id {
            children.push(WbxmlNode::text(PAGE_AIRSYNC, "CollectionId", id));
        }
        if let Some(status) = status {
            children.push(WbxmlNode::text(PAGE_AIRSYNC, "Status", status));
        }
        if let Some(responses) = responses {
            children.push(responses);
        }
        WbxmlNode::with_children(PAGE_AIRSYNC, "Collection", children)
    }

    #[test]
    fn parse_bootstrap_rejects_abnormal_status_collection_and_sync_key() {
        let status3 = parse_bootstrap_response(STATUS3_RESPONSE_FIXTURE, "2").unwrap_err();
        assert!(matches!(status3, Error::Protocol(_)));
        assert!(
            status3.to_string().contains("SyncKey is invalid"),
            "{status3}"
        );

        let top3 = sync_response_with(
            Some("3"),
            Some(collection_node(Some("5"), Some("2"), Some("1"), None)),
            Vec::new(),
        );
        let err = parse_bootstrap_response(&top3, "2").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("SyncKey is invalid"), "{err}");

        let mismatch = sync_response_with(
            None,
            Some(collection_node(Some("5"), Some("9"), Some("1"), None)),
            Vec::new(),
        );
        let err = parse_bootstrap_response(&mismatch, "2").unwrap_err();
        assert!(err.to_string().contains("CollectionId"), "{err}");

        let missing_id = sync_response_with(
            None,
            Some(collection_node(Some("5"), None, Some("1"), None)),
            Vec::new(),
        );
        let err = parse_bootstrap_response(&missing_id, "2").unwrap_err();
        assert!(err.to_string().contains("CollectionId"), "{err}");

        for key in [Some("0"), Some("  "), None] {
            let bytes = sync_response_with(
                None,
                Some(collection_node(key, Some("2"), Some("1"), None)),
                Vec::new(),
            );
            let err = parse_bootstrap_response(&bytes, "2").unwrap_err();
            assert!(matches!(err, Error::Protocol(_)));
            assert!(err.to_string().contains("SyncKey"), "{key:?}: {err}");
        }

        let missing_collection_status = sync_response_with(
            None,
            Some(collection_node(Some("5"), Some("2"), None, None)),
            Vec::new(),
        );
        let err = parse_bootstrap_response(&missing_collection_status, "2").unwrap_err();
        assert!(err.to_string().contains("Collection Status"), "{err}");

        let duplicate_collection = sync_response_with(
            None,
            Some(collection_node(Some("5"), Some("2"), Some("1"), None)),
            vec![collection_node(Some("5"), Some("2"), Some("1"), None)],
        );
        let err = parse_bootstrap_response(&duplicate_collection, "2").unwrap_err();
        assert!(err.to_string().contains("multiple Collection"), "{err}");

        let missing_collection = sync_response_with(None, None, Vec::new());
        let err = parse_bootstrap_response(&missing_collection, "2").unwrap_err();
        assert!(err.to_string().contains("Collection"), "{err}");
    }

    fn add_entry(client_id: Option<&str>, server_id: &str, status: &str) -> WbxmlNode {
        let mut children = Vec::new();
        if let Some(client_id) = client_id {
            children.push(WbxmlNode::text(PAGE_AIRSYNC, "ClientId", client_id));
        }
        children.push(WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id));
        children.push(WbxmlNode::text(PAGE_AIRSYNC, "Status", status));
        WbxmlNode::with_children(PAGE_AIRSYNC, "Add", children)
    }

    fn delete_entry(server_id: &str, status: &str) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AIRSYNC,
            "Delete",
            vec![
                WbxmlNode::text(PAGE_AIRSYNC, "ServerId", server_id),
                WbxmlNode::text(PAGE_AIRSYNC, "Status", status),
            ],
        )
    }

    #[test]
    fn add_response_requires_exact_single_result_and_collection() {
        let duplicate = sync_response_with(
            None,
            Some(collection_node(
                Some("10"),
                Some("2"),
                Some("1"),
                Some(WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Responses",
                    vec![
                        add_entry(Some(CLIENT_ID), "2:one", "1"),
                        add_entry(Some(CLIENT_ID), "2:two", "1"),
                    ],
                )),
            )),
            Vec::new(),
        );
        let err = parse_add_response(&duplicate, "2", Some(CLIENT_ID)).unwrap_err();
        assert!(err.to_string().contains("duplicate Add"), "{err}");

        let collection_mismatch = sync_response_with(
            None,
            Some(collection_node(
                Some("10"),
                Some("9"),
                Some("1"),
                Some(WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Responses",
                    vec![add_entry(Some(CLIENT_ID), "2:one", "1")],
                )),
            )),
            Vec::new(),
        );
        let err = parse_add_response(&collection_mismatch, "2", Some(CLIENT_ID)).unwrap_err();
        assert!(err.to_string().contains("CollectionId"), "{err}");

        let missing_client_id = sync_response_with(
            None,
            Some(collection_node(
                Some("10"),
                Some("2"),
                Some("1"),
                Some(WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Responses",
                    vec![add_entry(None, "2:one", "1")],
                )),
            )),
            Vec::new(),
        );
        let err = parse_add_response(&missing_client_id, "2", Some(CLIENT_ID)).unwrap_err();
        assert!(err.to_string().contains("ClientId"), "{err}");

        let no_result = sync_response_with(
            None,
            Some(collection_node(Some("10"), Some("2"), Some("1"), None)),
            Vec::new(),
        );
        let err = parse_add_response(&no_result, "2", Some(CLIENT_ID)).unwrap_err();
        assert!(err.to_string().contains("missing Responses/Add"), "{err}");
    }

    #[test]
    fn delete_response_requires_exact_single_result_and_collection() {
        let mismatch = sync_response_with(
            None,
            Some(collection_node(
                Some("10"),
                Some("2"),
                Some("1"),
                Some(WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Responses",
                    vec![delete_entry("2:other", "1")],
                )),
            )),
            Vec::new(),
        );
        let err = parse_delete_response(&mismatch, "2", "2:old").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("2:old"), "{err}");

        let duplicate = sync_response_with(
            None,
            Some(collection_node(
                Some("10"),
                Some("2"),
                Some("1"),
                Some(WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Responses",
                    vec![delete_entry("2:old", "1"), delete_entry("2:old", "1")],
                )),
            )),
            Vec::new(),
        );
        let err = parse_delete_response(&duplicate, "2", "2:old").unwrap_err();
        assert!(err.to_string().contains("duplicate Delete"), "{err}");

        let collection_mismatch = sync_response_with(
            None,
            Some(collection_node(
                Some("10"),
                Some("9"),
                Some("1"),
                Some(WbxmlNode::with_children(
                    PAGE_AIRSYNC,
                    "Responses",
                    vec![delete_entry("2:old", "1")],
                )),
            )),
            Vec::new(),
        );
        let err = parse_delete_response(&collection_mismatch, "2", "2:old").unwrap_err();
        assert!(err.to_string().contains("CollectionId"), "{err}");

        let no_result = sync_response_with(
            None,
            Some(collection_node(Some("10"), Some("2"), Some("1"), None)),
            Vec::new(),
        );
        let err = parse_delete_response(&no_result, "2", "2:old").unwrap_err();
        assert!(err.to_string().contains("no Delete result"), "{err}");
    }
}
