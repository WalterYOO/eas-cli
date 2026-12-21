//! MoveItems 请求编码与响应解析（DESIGN.md §4.3 / PLAN.md P6）。
//!
//! 请求（page 5 / Move）：
//! ```xml
//! <MoveItems xmlns="Move">
//!   <Move><SrcMsgId>…</SrcMsgId><SrcFldId>…</SrcFldId><DstFldId>…</DstFldId></Move>
//! </MoveItems>
//! ```
//!
//! 响应：
//! ```xml
//! <MoveItems xmlns="Move">
//!   <Response><SrcMsgId>…</SrcMsgId><Status>3</Status><DstMsgId>5:…</DstMsgId></Response>
//! </MoveItems>
//! ```
//!
//! 注意：MoveItems 的成功状态码是 **3**（不是 1）；非 3 一律返回可读 [`Error::Protocol`]。

use crate::error::{Error, Result};
use crate::wbxml::tokens::PAGE_MOVE;
use crate::wbxml::{decode, encode, WbxmlNode};

/// MoveItems 逐项成功状态码（Move 规范：3 = Success）。
pub const MOVE_STATUS_SUCCESS: u16 = 3;

fn ensure_non_empty(field: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        Err(Error::InvalidInput(format!("{field} must not be empty")))
    } else {
        Ok(())
    }
}

/// 构造 MoveItems 请求的 WBXML 字节（page 5：`MoveItems/Move{SrcMsgId,SrcFldId,DstFldId}`）。
pub fn build_move_request(src_msg_id: &str, src_fld_id: &str, dst_fld_id: &str) -> Result<Vec<u8>> {
    ensure_non_empty("SrcMsgId", src_msg_id)?;
    ensure_non_empty("SrcFldId", src_fld_id)?;
    ensure_non_empty("DstFldId", dst_fld_id)?;
    let mv = WbxmlNode::with_children(
        PAGE_MOVE,
        "Move",
        vec![
            WbxmlNode::text(PAGE_MOVE, "SrcMsgId", src_msg_id),
            WbxmlNode::text(PAGE_MOVE, "SrcFldId", src_fld_id),
            WbxmlNode::text(PAGE_MOVE, "DstFldId", dst_fld_id),
        ],
    );
    let root = WbxmlNode::with_children(PAGE_MOVE, "MoveItems", vec![mv]);
    Ok(encode(&root)?)
}

/// MoveItems 成功响应解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveOutcome {
    pub src_msg_id: String,
    pub dst_msg_id: String,
    pub status: u16,
}

/// MoveItems `Status` 码的可读含义（PLAN.md P6 实测/规范）。
pub fn move_status_description(code: u16) -> &'static str {
    match code {
        1 => "invalid source message",
        2 => "invalid destination folder",
        3 => "success",
        4 => "source and destination folders are the same",
        5 => "invalid source folder",
        6 => "invalid destination message",
        7 => "server error",
        _ => "unknown MoveItems status",
    }
}

fn required_text(node: &WbxmlNode, name: &str) -> Result<String> {
    let text = node
        .child_named(PAGE_MOVE, name)
        .and_then(WbxmlNode::text_value)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| Error::Protocol(format!("MoveItems response missing {name}")))?;
    Ok(text.to_string())
}

/// 解析 MoveItems 响应。
///
/// - 空 body / 非法 WBXML / 缺 `MoveItems` / 缺 `Response` / 缺 `SrcMsgId`、`Status` 或
///   `DstMsgId` → 可读 [`Error::Protocol`]；
/// - `Status != 3` → 返回含状态码与可读含义的 [`Error::Protocol`]；
/// - 多个 `Response` 时取第一个。
pub fn parse_move_response(bytes: &[u8]) -> Result<MoveOutcome> {
    if bytes.is_empty() {
        return Err(Error::Protocol("MoveItems response is empty".to_string()));
    }
    let nodes = decode(bytes)
        .map_err(|err| Error::Protocol(format!("invalid MoveItems WBXML response: {err}")))?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_MOVE && node.name == Some("MoveItems"))
        .ok_or_else(|| {
            Error::Protocol("MoveItems response missing MoveItems element".to_string())
        })?;
    let response = root.child_named(PAGE_MOVE, "Response").ok_or_else(|| {
        Error::Protocol("MoveItems response missing Response element".to_string())
    })?;

    let src_msg_id = required_text(response, "SrcMsgId")?;
    let status_text = required_text(response, "Status")?;
    let status: u16 = status_text.trim().parse().map_err(|_| {
        Error::Protocol(format!(
            "MoveItems response has invalid Status value: {:?}",
            status_text
        ))
    })?;
    if status != MOVE_STATUS_SUCCESS {
        return Err(Error::Protocol(format!(
            "MoveItems failed: Status={status} ({})",
            move_status_description(status)
        )));
    }
    let dst_msg_id = required_text(response, "DstMsgId")?;
    Ok(MoveOutcome {
        src_msg_id,
        dst_msg_id,
        status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `MoveItems/Move{SrcMsgId="1:abc", SrcFldId="1", DstFldId="5"}`。
    const REQUEST_GOLDEN: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // WBXML header
        0x00, 0x05, // SWITCH_PAGE Move (5)
        0x45, // MoveItems
        0x46, // Move
        0x47, 0x03, b'1', b':', b'a', b'b', b'c', 0x00, 0x01, // SrcMsgId "1:abc"
        0x48, 0x03, b'1', 0x00, 0x01, // SrcFldId "1"
        0x49, 0x03, b'5', 0x00, 0x01, // DstFldId "5"
        0x01, // END Move
        0x01, // END MoveItems
    ];

    /// 成功响应：Status=3，DstMsgId="5:abc"。
    const RESPONSE_SUCCESS: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x05, // SWITCH_PAGE Move
        0x45, // MoveItems
        0x4A, // Response
        0x47, 0x03, b'1', b':', b'a', b'b', b'c', 0x00, 0x01, // SrcMsgId "1:abc"
        0x4B, 0x03, b'3', 0x00, 0x01, // Status "3"
        0x4C, 0x03, b'5', b':', b'a', b'b', b'c', 0x00, 0x01, // DstMsgId "5:abc"
        0x01, // END Response
        0x01, // END MoveItems
    ];

    /// Status=2（无效目标文件夹），无 DstMsgId。
    const RESPONSE_STATUS_2: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x05, // SWITCH_PAGE Move
        0x45, // MoveItems
        0x4A, // Response
        0x47, 0x03, b'1', b':', b'a', b'b', b'c', 0x00, 0x01, // SrcMsgId
        0x4B, 0x03, b'2', 0x00, 0x01, // Status "2"
        0x01, // END Response
        0x01, // END MoveItems
    ];

    /// Status=4（源与目标相同）。
    const RESPONSE_STATUS_4: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x05, // SWITCH_PAGE Move
        0x45, // MoveItems
        0x4A, // Response
        0x47, 0x03, b'1', b':', b'a', b'b', b'c', 0x00, 0x01, // SrcMsgId
        0x4B, 0x03, b'4', 0x00, 0x01, // Status "4"
        0x01, // END Response
        0x01, // END MoveItems
    ];

    /// Status=7（服务端错误）。
    const RESPONSE_STATUS_7: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x05, // SWITCH_PAGE Move
        0x45, // MoveItems
        0x4A, // Response
        0x47, 0x03, b'1', b':', b'a', b'b', b'c', 0x00, 0x01, // SrcMsgId
        0x4B, 0x03, b'7', 0x00, 0x01, // Status "7"
        0x01, // END Response
        0x01, // END MoveItems
    ];

    /// Status=3 但缺 DstMsgId。
    const RESPONSE_MISSING_DST: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x05, // SWITCH_PAGE Move
        0x45, // MoveItems
        0x4A, // Response
        0x47, 0x03, b'1', b':', b'a', b'b', b'c', 0x00, 0x01, // SrcMsgId
        0x4B, 0x03, b'3', 0x00, 0x01, // Status "3"
        0x01, // END Response
        0x01, // END MoveItems
    ];

    /// MoveItems 内没有 Response。
    const RESPONSE_NO_RESPONSE: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x05, // SWITCH_PAGE Move
        0x05, // MoveItems（空元素）
    ];

    /// Response 缺 SrcMsgId。
    const RESPONSE_MISSING_SRC: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x05, // SWITCH_PAGE Move
        0x45, // MoveItems
        0x4A, // Response
        0x4B, 0x03, b'3', 0x00, 0x01, // Status "3"
        0x4C, 0x03, b'5', b':', b'a', b'b', b'c', 0x00, 0x01, // DstMsgId "5:abc"
        0x01, // END Response
        0x01, // END MoveItems
    ];

    /// 非 MoveItems 根（AirSync Sync）。
    const RESPONSE_WRONG_ROOT: &[u8] = &[
        0x03, 0x01, 0x6A, 0x00, // header
        0x00, 0x00, // SWITCH_PAGE AirSync (0)
        0x05, // Sync（空元素）
    ];

    #[test]
    fn build_move_request_matches_golden_bytes() {
        assert_eq!(
            build_move_request("1:abc", "1", "5").expect("build move request"),
            REQUEST_GOLDEN
        );
    }

    #[test]
    fn build_move_request_rejects_empty_fields() {
        for (src_msg, src_fld, dst_fld) in [
            ("", "1", "5"),
            ("  ", "1", "5"),
            ("1:abc", "", "5"),
            ("1:abc", " ", "5"),
            ("1:abc", "1", ""),
            ("1:abc", "1", "  "),
        ] {
            let err = build_move_request(src_msg, src_fld, dst_fld).unwrap_err();
            assert!(matches!(err, Error::InvalidInput(_)), "{err}");
        }
    }

    #[test]
    fn parse_move_response_success_fixture() {
        let outcome = parse_move_response(RESPONSE_SUCCESS).expect("parse move success");
        assert_eq!(
            outcome,
            MoveOutcome {
                src_msg_id: "1:abc".to_string(),
                dst_msg_id: "5:abc".to_string(),
                status: 3,
            }
        );
    }

    #[test]
    fn parse_move_response_non_success_status_reports_code_and_meaning() {
        let err = parse_move_response(RESPONSE_STATUS_2).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("MoveItems failed"), "message={message}");
        assert!(message.contains("Status=2"), "message={message}");
        assert!(
            message.contains("invalid destination folder"),
            "message={message}"
        );

        let err = parse_move_response(RESPONSE_STATUS_4).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("Status=4"), "message={message}");
        assert!(
            message.contains("source and destination folders are the same"),
            "message={message}"
        );

        let err = parse_move_response(RESPONSE_STATUS_7).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("Status=7"), "message={message}");
        assert!(message.contains("server error"), "message={message}");

        assert_eq!(move_status_description(1), "invalid source message");
        assert_eq!(move_status_description(3), "success");
        assert_eq!(move_status_description(5), "invalid source folder");
        assert_eq!(move_status_description(6), "invalid destination message");
        assert_eq!(move_status_description(99), "unknown MoveItems status");
    }

    #[test]
    fn parse_move_response_missing_fields_and_response_error() {
        let err = parse_move_response(RESPONSE_MISSING_DST).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("DstMsgId"), "{err}");

        let err = parse_move_response(RESPONSE_NO_RESPONSE).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("Response"), "{err}");

        let err = parse_move_response(RESPONSE_MISSING_SRC).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("SrcMsgId"), "{err}");
    }

    #[test]
    fn parse_move_response_rejects_empty_invalid_and_wrong_root() {
        let err = parse_move_response(&[]).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("empty"));

        let err = parse_move_response(b"garbage").unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("WBXML"));

        let err = parse_move_response(&RESPONSE_SUCCESS[..8]).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));

        let err = parse_move_response(RESPONSE_WRONG_ROOT).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("MoveItems"), "{err}");
    }
}
