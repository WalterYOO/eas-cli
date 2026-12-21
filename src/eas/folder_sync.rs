//! FolderSync 请求编码与响应解析（DESIGN.md §4.3）。
//!
//! 请求：
//! ```xml
//! <FolderSync xmlns="FolderHierarchy"><SyncKey>0</SyncKey></FolderSync>
//! ```
//! 响应解析 `FolderHierarchy.Status`、`SyncKey`、`Changes.Add{ServerId, ParentId, Type, DisplayName}`。

use crate::eas::models::Folder;
use crate::eas::status;
use crate::error::{Error, Result};
use crate::wbxml::{decode, encode, tokens, WbxmlNode};

/// 构造 FolderSync 请求的 WBXML 字节（含 4 字节文档头）。
pub fn build_request(sync_key: &str) -> Result<Vec<u8>> {
    let request = WbxmlNode::with_children(
        tokens::PAGE_FOLDER_HIERARCHY,
        "FolderSync",
        vec![WbxmlNode::text(
            tokens::PAGE_FOLDER_HIERARCHY,
            "SyncKey",
            sync_key,
        )],
    );
    Ok(encode(&request)?)
}

/// FolderSync 响应解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSyncResponse {
    /// `FolderHierarchy.Status`，成功为 1。
    pub status: u16,
    /// 服务器返回的新 SyncKey（全量同步为下一个 key）。
    pub sync_key: Option<String>,
    /// `Changes.Add` 中的文件夹列表。
    pub folders: Vec<Folder>,
}

/// 解析 FolderSync 响应字节。
///
/// `Status != 1` 时返回可读的 [`Error::Protocol`]；忽略不相关/未知节点。
pub fn parse_response(bytes: &[u8]) -> Result<FolderSyncResponse> {
    let nodes = decode(bytes)?;
    let root = nodes
        .iter()
        .find(|node| node.page == tokens::PAGE_FOLDER_HIERARCHY && node.name == Some("FolderSync"))
        .ok_or_else(|| Error::Protocol("FolderSync response missing FolderSync element".into()))?;

    let status_text = required_text(root, "Status")?;
    let status: u16 = status_text.trim().parse().map_err(|_| {
        Error::Protocol(format!(
            "FolderSync response has invalid Status value: {:?}",
            status_text
        ))
    })?;
    status::ensure_success("FolderSync", status)?;

    let sync_key = root
        .child_named(tokens::PAGE_FOLDER_HIERARCHY, "SyncKey")
        .and_then(WbxmlNode::text_value)
        .map(str::to_string);

    let mut folders = Vec::new();
    if let Some(changes) = root.child_named(tokens::PAGE_FOLDER_HIERARCHY, "Changes") {
        for child in &changes.children {
            if child.page != tokens::PAGE_FOLDER_HIERARCHY || child.name != Some("Add") {
                continue;
            }
            let server_id = required_text(child, "ServerId")?;
            let parent_id = required_text(child, "ParentId")?;
            let display_name = required_text(child, "DisplayName")?;
            let type_text = required_text(child, "Type")?;
            let folder_type: u8 = type_text.trim().parse().map_err(|_| {
                Error::Protocol(format!(
                    "FolderSync Add entry has invalid Type value: {:?}",
                    type_text
                ))
            })?;
            folders.push(Folder {
                server_id,
                parent_id,
                display_name,
                folder_type,
            });
        }
    }

    Ok(FolderSyncResponse {
        status,
        sync_key,
        folders,
    })
}

fn required_text(node: &WbxmlNode, name: &str) -> Result<String> {
    node.child_named(tokens::PAGE_FOLDER_HIERARCHY, name)
        .and_then(WbxmlNode::text_value)
        .map(str::to_string)
        .ok_or_else(|| Error::Protocol(format!("FolderSync response missing {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wbxml::WbxmlValue;

    fn folder_fixture() -> &'static [u8] {
        include_bytes!("../../tests/fixtures/foldersync_raw.wbxml")
    }

    fn synthetic_response(status: &str, folders: Vec<WbxmlNode>) -> Vec<u8> {
        let mut children = vec![
            WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "Status", status),
            WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "SyncKey", "1"),
        ];
        if !folders.is_empty() {
            children.push(WbxmlNode::with_children(
                tokens::PAGE_FOLDER_HIERARCHY,
                "Changes",
                folders,
            ));
        }
        let root = WbxmlNode::with_children(tokens::PAGE_FOLDER_HIERARCHY, "FolderSync", children);
        encode(&root).expect("encode synthetic FolderSync response")
    }

    fn add_node(server_id: &str, folder_type: &str) -> WbxmlNode {
        WbxmlNode::with_children(
            tokens::PAGE_FOLDER_HIERARCHY,
            "Add",
            vec![
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "ServerId", server_id),
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "ParentId", "0"),
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "DisplayName", "测试"),
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "Type", folder_type),
            ],
        )
    }

    #[test]
    fn build_request_matches_golden_bytes() {
        let expected = vec![
            0x03, 0x01, 0x6A, 0x00, // header: WBXML 1.3, public id 1, UTF-8, strtbl len 0
            0x00, 0x07, // SWITCH_PAGE -> FolderHierarchy
            0x56, // FolderSync (0x16 | 0x40)
            0x52, // SyncKey (0x12 | 0x40)
            0x03, b'0', 0x00, // STR_I "0"
            0x01, 0x01, // END SyncKey, END FolderSync
        ];
        assert_eq!(build_request("0").expect("build request"), expected);
    }

    #[test]
    fn parses_foldersync_fixture() {
        let response = parse_response(folder_fixture()).expect("parse FolderSync fixture");
        assert_eq!(response.status, 1);
        assert_eq!(response.sync_key.as_deref(), Some("1"));
        assert_eq!(response.folders.len(), 7);

        let expected = [
            ("1", "0", "收件箱", 2u8),
            ("2", "0", "草稿箱", 3),
            ("3", "0", "已发送", 5),
            ("4", "0", "已删除", 4),
            ("5", "0", "垃圾邮件", 12),
            ("Contact:DEFAULT", "0", "CONTACTS", 9),
            ("Event:DEFAULT", "0", "CALENDAR", 8),
        ];
        for (folder, (id, parent, name, folder_type)) in response.folders.iter().zip(expected) {
            assert_eq!(folder.server_id, id);
            assert_eq!(folder.parent_id, parent);
            assert_eq!(folder.display_name, name);
            assert_eq!(folder.folder_type, folder_type);
        }
    }

    #[test]
    fn non_success_status_returns_readable_protocol_error() {
        let raw = synthetic_response("9", vec![]);
        let err = parse_response(&raw).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("FolderSync"));
        assert!(message.contains('9'));
        assert!(message.contains("InvalidSyncKey"));

        let raw = synthetic_response("3", vec![]);
        let err = parse_response(&raw).unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(message.contains('3'));

        // 未知码原样显示数字。
        let raw = synthetic_response("777", vec![]);
        let err = parse_response(&raw).unwrap_err();
        assert!(err.to_string().contains("777"));
    }

    #[test]
    fn unknown_nodes_and_extra_elements_are_ignored() {
        let mut unknown = WbxmlNode::from_token(tokens::PAGE_FOLDER_HIERARCHY, 0x3F);
        unknown.value = WbxmlValue::Text("ignored".to_string());

        let mut add = add_node("42", "2");
        let mut unknown_child = WbxmlNode::from_token(tokens::PAGE_FOLDER_HIERARCHY, 0x3E);
        unknown_child.value = WbxmlValue::Text("also ignored".to_string());
        add.children.push(unknown_child);

        let root = WbxmlNode::with_children(
            tokens::PAGE_FOLDER_HIERARCHY,
            "FolderSync",
            vec![
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "Status", "1"),
                unknown,
                WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "SyncKey", "7"),
                WbxmlNode::with_children(tokens::PAGE_FOLDER_HIERARCHY, "Changes", vec![add]),
            ],
        );
        let raw = encode(&root).expect("encode");
        let response = parse_response(&raw).expect("parse with unknown nodes");
        assert_eq!(response.status, 1);
        assert_eq!(response.sync_key.as_deref(), Some("7"));
        assert_eq!(
            response.folders,
            vec![Folder {
                server_id: "42".to_string(),
                parent_id: "0".to_string(),
                display_name: "测试".to_string(),
                folder_type: 2,
            }]
        );
    }

    #[test]
    fn malformed_responses_return_protocol_errors() {
        // 缺失根元素
        let root = WbxmlNode::with_children(
            tokens::PAGE_FOLDER_HIERARCHY,
            "Changes",
            vec![add_node("1", "2")],
        );
        let raw = encode(&root).unwrap();
        assert!(matches!(parse_response(&raw), Err(Error::Protocol(_))));

        // 缺失 Status
        let root = WbxmlNode::with_children(
            tokens::PAGE_FOLDER_HIERARCHY,
            "FolderSync",
            vec![WbxmlNode::text(
                tokens::PAGE_FOLDER_HIERARCHY,
                "SyncKey",
                "1",
            )],
        );
        let raw = encode(&root).unwrap();
        assert!(matches!(parse_response(&raw), Err(Error::Protocol(_))));

        // Status 非法数字
        let raw = synthetic_response("abc", vec![]);
        assert!(matches!(parse_response(&raw), Err(Error::Protocol(_))));

        // Add 缺少必需字段
        let add = WbxmlNode::with_children(
            tokens::PAGE_FOLDER_HIERARCHY,
            "Add",
            vec![WbxmlNode::text(
                tokens::PAGE_FOLDER_HIERARCHY,
                "ServerId",
                "1",
            )],
        );
        let raw = synthetic_response("1", vec![add]);
        assert!(matches!(parse_response(&raw), Err(Error::Protocol(_))));

        // Type 非数字
        let mut add = add_node("1", "2");
        add.children[3] = WbxmlNode::text(tokens::PAGE_FOLDER_HIERARCHY, "Type", "not-a-number");
        let raw = synthetic_response("1", vec![add]);
        assert!(matches!(parse_response(&raw), Err(Error::Protocol(_))));

        // 非 WBXML 字节
        assert!(matches!(
            parse_response(&[0xFF, 0x00]),
            Err(Error::Wbxml(_))
        ));
    }
}
