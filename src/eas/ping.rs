//! Ping 长轮询请求编码与响应解析（WBXML page 13）。
//!
//! 请求：
//! ```xml
//! <Ping><HeartbeatInterval>60</HeartbeatInterval><Folders>
//!   <Folder><Id>1</Id><Class>Email</Class></Folder>
//! </Folders></Ping>
//! ```
//! 响应：
//! - `Status=1`：心跳间隔内无变化（服务端会挂满整个 HeartbeatInterval 才返回）。
//! - `Status=2`：有变化；`Ping.Folders/Folder` 的直接文本是发生变化的 folder server_id。
//! - `Status=5`：心跳非法；服务端可附带 `Ping.HeartbeatInterval` 建议值。
use std::collections::HashSet;

use crate::error::{Error, Result};
use crate::wbxml::{decode, encode, tokens, WbxmlNode};

/// 合法心跳下限（秒）。
pub const MIN_HEARTBEAT: u32 = 60;
/// 合法心跳上限（秒）。
pub const MAX_HEARTBEAT: u32 = 8000;
/// 默认心跳（秒）。
pub const DEFAULT_HEARTBEAT: u32 = 60;

/// Ping 响应的分类结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PingResponse {
    /// `Status=1`：心跳内无变化。
    NoChanges,
    /// `Status=2`：有变化；按服务端顺序排列的变化文件夹 server_id（已去重、忽略空串）。
    Changes(Vec<String>),
    /// `Status=5`：心跳非法；附带服务端返回的 `HeartbeatInterval`（若可解析）。
    HeartbeatInvalid { server_heartbeat: Option<u32> },
}

/// 校验心跳是否在服务端接受的范围内。
pub fn validate_heartbeat(seconds: u32) -> Result<()> {
    if (MIN_HEARTBEAT..=MAX_HEARTBEAT).contains(&seconds) {
        Ok(())
    } else {
        Err(Error::Config(format!(
            "invalid heartbeat {seconds}: valid range is {MIN_HEARTBEAT}..={MAX_HEARTBEAT} seconds"
        )))
    }
}

/// 构造 Ping 请求的 WBXML 字节（含 4 字节文档头）。
///
/// `folders` 为 `(server_id, class)` 列表（邮件文件夹 class 为 `"Email"`）；必须非空。
pub fn build_request(heartbeat: u32, folders: &[(&str, &str)]) -> Result<Vec<u8>> {
    validate_heartbeat(heartbeat)?;
    if folders.is_empty() {
        return Err(Error::InvalidInput(
            "Ping requires at least one folder".to_string(),
        ));
    }
    let folder_nodes: Vec<WbxmlNode> = folders
        .iter()
        .map(|(server_id, class)| {
            WbxmlNode::with_children(
                tokens::PAGE_PING,
                "Folder",
                vec![
                    WbxmlNode::text(tokens::PAGE_PING, "Id", *server_id),
                    WbxmlNode::text(tokens::PAGE_PING, "Class", *class),
                ],
            )
        })
        .collect();
    let root = WbxmlNode::with_children(
        tokens::PAGE_PING,
        "Ping",
        vec![
            WbxmlNode::text(
                tokens::PAGE_PING,
                "HeartbeatInterval",
                heartbeat.to_string(),
            ),
            WbxmlNode::with_children(tokens::PAGE_PING, "Folders", folder_nodes),
        ],
    );
    Ok(encode(&root)?)
}

/// 解析 Ping 响应字节。
///
/// - 缺失/非法 `Status`、未知 Status、坏 WBXML 均返回可读 [`Error::Protocol`]（不 panic）。
/// - `Status=2` 兼容缺少 `<Folders>` 的响应（返回空列表）。
pub fn parse_response(bytes: &[u8]) -> Result<PingResponse> {
    let nodes = decode(bytes)
        .map_err(|err| Error::Protocol(format!("invalid Ping WBXML response: {err}")))?;
    let root = nodes
        .iter()
        .find(|node| node.page == tokens::PAGE_PING && node.name == Some("Ping"))
        .ok_or_else(|| Error::Protocol("Ping response missing Ping element".to_string()))?;
    let status_node = root
        .child_named(tokens::PAGE_PING, "Status")
        .ok_or_else(|| Error::Protocol("Ping response missing Status".to_string()))?;
    let status_text = status_node
        .text_value()
        .ok_or_else(|| Error::Protocol("Ping response has empty Status".to_string()))?
        .trim();
    let status: u16 = status_text.parse().map_err(|_| {
        Error::Protocol(format!(
            "Ping response has invalid Status value: {status_text:?}"
        ))
    })?;
    match status {
        1 => Ok(PingResponse::NoChanges),
        2 => {
            let mut changed = Vec::new();
            let mut seen = HashSet::new();
            if let Some(folders) = root.child_named(tokens::PAGE_PING, "Folders") {
                for folder in &folders.children {
                    if folder.page != tokens::PAGE_PING || folder.name != Some("Folder") {
                        continue;
                    }
                    let Some(text) = folder.text_value() else {
                        continue;
                    };
                    let server_id = text.trim();
                    if server_id.is_empty() {
                        continue;
                    }
                    if seen.insert(server_id.to_string()) {
                        changed.push(server_id.to_string());
                    }
                }
            }
            Ok(PingResponse::Changes(changed))
        }
        5 => {
            let server_heartbeat = root
                .child_named(tokens::PAGE_PING, "HeartbeatInterval")
                .and_then(WbxmlNode::text_value)
                .and_then(|text| text.trim().parse::<u32>().ok());
            Ok(PingResponse::HeartbeatInvalid { server_heartbeat })
        }
        other => Err(Error::Protocol(format!(
            "Ping failed: Status={other} (unknown Ping status)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wbxml::WbxmlValue;

    /// 真实服务端 Status=2、folder=1 的 20 字节响应（已脱敏）。
    const STATUS_2_FOLDER_1_HEX: &[u8] = &[
        0x03, 0x01, 0x6a, 0x00, 0x00, 0x0d, 0x45, 0x47, 0x03, 0x32, 0x00, 0x01, 0x49, 0x4a, 0x03,
        0x31, 0x00, 0x01, 0x01, 0x01,
    ];

    fn encode_ping(children: Vec<WbxmlNode>) -> Vec<u8> {
        encode(&WbxmlNode::with_children(
            tokens::PAGE_PING,
            "Ping",
            children,
        ))
        .expect("encode Ping response")
    }

    fn status_response(status: &str) -> Vec<u8> {
        encode_ping(vec![WbxmlNode::text(tokens::PAGE_PING, "Status", status)])
    }

    fn changes_response(folders: Vec<WbxmlNode>) -> Vec<u8> {
        encode_ping(vec![
            WbxmlNode::text(tokens::PAGE_PING, "Status", "2"),
            WbxmlNode::with_children(tokens::PAGE_PING, "Folders", folders),
        ])
    }

    #[test]
    fn heartbeat_validation_boundaries() {
        for bad in [0, 1, 30, 59, 8001, 10_000, u32::MAX] {
            let err = validate_heartbeat(bad).unwrap_err();
            assert!(matches!(err, Error::Config(_)), "bad={bad}: {err:?}");
            let message = err.to_string();
            assert!(message.contains("60..=8000"), "bad={bad}: {message}");
        }
        for good in [60, 61, 300, 3540, 8000] {
            assert!(validate_heartbeat(good).is_ok(), "good={good}");
        }
        assert_eq!(MIN_HEARTBEAT, 60);
        assert_eq!(MAX_HEARTBEAT, 8000);
        assert_eq!(DEFAULT_HEARTBEAT, 60);
    }

    #[test]
    fn build_request_rejects_invalid_heartbeat_and_empty_folders() {
        let err = build_request(59, &[("1", "Email")]).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(err.to_string().contains("60..=8000"));
        let err = build_request(8001, &[("1", "Email")]).unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        let err = build_request(60, &[]).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)));
        assert!(err.to_string().contains("folder"));
    }

    #[test]
    fn build_request_roundtrips_via_wbxml_decode() {
        let bytes = build_request(60, &[("1", "Email"), ("3", "Email")]).expect("build");
        assert_eq!(&bytes[..4], &[0x03, 0x01, 0x6a, 0x00]);
        let nodes = decode(&bytes).expect("decode");
        assert_eq!(nodes.len(), 1);
        let root = &nodes[0];
        assert_eq!(root.page, tokens::PAGE_PING);
        assert_eq!(root.name, Some("Ping"));
        assert_eq!(
            root.child_named(tokens::PAGE_PING, "HeartbeatInterval")
                .and_then(WbxmlNode::text_value),
            Some("60")
        );
        let folders = root
            .child_named(tokens::PAGE_PING, "Folders")
            .expect("Folders");
        assert_eq!(folders.children.len(), 2);
        let parsed: Vec<(String, String)> = folders
            .children
            .iter()
            .map(|folder| {
                assert_eq!(folder.page, tokens::PAGE_PING);
                assert_eq!(folder.name, Some("Folder"));
                let id = folder
                    .child_named(tokens::PAGE_PING, "Id")
                    .and_then(WbxmlNode::text_value)
                    .expect("Id")
                    .to_string();
                let class = folder
                    .child_named(tokens::PAGE_PING, "Class")
                    .and_then(WbxmlNode::text_value)
                    .expect("Class")
                    .to_string();
                (id, class)
            })
            .collect();
        assert_eq!(
            parsed,
            vec![
                ("1".to_string(), "Email".to_string()),
                ("3".to_string(), "Email".to_string()),
            ]
        );
    }

    #[test]
    fn build_request_golden_bytes_match_server_shape() {
        let bytes = build_request(60, &[("1", "Email")]).expect("build");
        // 头 + SWITCH_PAGE 13 + Ping{HeartbeatInterval "60" + Folders{Folder{Id "1", Class "Email"}}}
        assert_eq!(
            bytes,
            vec![
                0x03, 0x01, 0x6a, 0x00, // WBXML header
                0x00, 0x0d, // SWITCH_PAGE -> Ping
                0x45, // Ping (with content)
                0x48, 0x03, b'6', b'0', 0x00, 0x01, // HeartbeatInterval=60
                0x49, // Folders
                0x4a, // Folder
                0x4b, 0x03, b'1', 0x00, 0x01, // Id=1
                0x4c, 0x03, b'E', b'm', b'a', b'i', b'l', 0x00, 0x01, // Class=Email
                0x01, // END Folder
                0x01, // END Folders
                0x01, // END Ping
            ]
        );
    }

    #[test]
    fn parses_status_1_no_changes() {
        assert_eq!(
            parse_response(&status_response("1")).expect("parse"),
            PingResponse::NoChanges
        );
    }

    #[test]
    fn parses_real_status_2_fixture() {
        assert_eq!(
            parse_response(STATUS_2_FOLDER_1_HEX).expect("parse fixture"),
            PingResponse::Changes(vec!["1".to_string()])
        );
    }

    #[test]
    fn parses_status_2_multiple_dedup_and_empty_entries() {
        let bytes = changes_response(vec![
            WbxmlNode::text(tokens::PAGE_PING, "Folder", "3"),
            WbxmlNode::text(tokens::PAGE_PING, "Folder", " 1 "),
            WbxmlNode::text(tokens::PAGE_PING, "Folder", "3"),
            WbxmlNode::text(tokens::PAGE_PING, "Folder", "   "),
            WbxmlNode::new(tokens::PAGE_PING, "Folder"),
            // 嵌套文本不是 Folder 的直接文本，应忽略。
            WbxmlNode::with_children(
                tokens::PAGE_PING,
                "Folder",
                vec![WbxmlNode::text(tokens::PAGE_PING, "Id", "9")],
            ),
            WbxmlNode::text(tokens::PAGE_PING, "Folder", "5"),
        ]);
        assert_eq!(
            parse_response(&bytes).expect("parse"),
            PingResponse::Changes(vec!["3".to_string(), "1".to_string(), "5".to_string()])
        );
    }

    #[test]
    fn parses_status_2_without_folders_element_as_empty_list() {
        let bytes = status_response("2");
        assert_eq!(
            parse_response(&bytes).expect("parse"),
            PingResponse::Changes(vec![])
        );
        let bytes = encode_ping(vec![
            WbxmlNode::text(tokens::PAGE_PING, "Status", "2"),
            WbxmlNode::new(tokens::PAGE_PING, "Folders"),
        ]);
        assert_eq!(
            parse_response(&bytes).expect("parse"),
            PingResponse::Changes(vec![])
        );
    }

    #[test]
    fn parses_status_5_with_and_without_server_heartbeat() {
        let bytes = encode_ping(vec![
            WbxmlNode::text(tokens::PAGE_PING, "Status", "5"),
            WbxmlNode::text(tokens::PAGE_PING, "HeartbeatInterval", "8000"),
        ]);
        assert_eq!(
            parse_response(&bytes).expect("parse"),
            PingResponse::HeartbeatInvalid {
                server_heartbeat: Some(8000)
            }
        );
        assert_eq!(
            parse_response(&status_response("5")).expect("parse"),
            PingResponse::HeartbeatInvalid {
                server_heartbeat: None
            }
        );
        let bytes = encode_ping(vec![
            WbxmlNode::text(tokens::PAGE_PING, "Status", "5"),
            WbxmlNode::text(tokens::PAGE_PING, "HeartbeatInterval", "not-a-number"),
        ]);
        assert_eq!(
            parse_response(&bytes).expect("parse"),
            PingResponse::HeartbeatInvalid {
                server_heartbeat: None
            }
        );
    }

    #[test]
    fn unknown_status_is_readable_protocol_error() {
        let err = parse_response(&status_response("7")).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains('7'), "{message}");
        assert!(message.contains("Ping"), "{message}");
    }

    #[test]
    fn missing_or_invalid_status_is_protocol_error() {
        // 缺 Status。
        let bytes = encode_ping(vec![WbxmlNode::text(tokens::PAGE_PING, "Folders", "")]);
        let err = parse_response(&bytes).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert!(err.to_string().contains("Status"), "{err}");
        // Status 为空元素。
        let bytes = encode_ping(vec![WbxmlNode::new(tokens::PAGE_PING, "Status")]);
        let err = parse_response(&bytes).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert!(err.to_string().contains("Status"), "{err}");
        // Status 非数字。
        let err = parse_response(&status_response("abc")).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert!(err.to_string().contains("abc"), "{err}");
    }

    #[test]
    fn malformed_or_empty_wbxml_returns_error_without_panic() {
        let err = parse_response(&[]).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let err = parse_response(&[0x03, 0x01, 0x6a, 0x00, 0x00, 0x0d, 0x45]).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        // 有效 WBXML 但根元素不是 Ping。
        let bytes = encode(&WbxmlNode::text(tokens::PAGE_PING, "Status", "1")).expect("encode");
        let err = parse_response(&bytes).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert!(err.to_string().contains("Ping"), "{err}");
    }

    #[test]
    fn status_with_opaque_content_is_rejected() {
        let bytes = encode(&WbxmlNode {
            page: tokens::PAGE_PING,
            token: tokens::lookup(tokens::PAGE_PING, "Status").expect("token"),
            name: Some("Status"),
            value: WbxmlValue::Opaque(b"1".to_vec()),
            children: vec![],
        })
        .expect("encode");
        let err = parse_response(&bytes).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
    }
}
