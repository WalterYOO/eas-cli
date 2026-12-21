//! 通用 DOM `WbxmlNode` 树 → WBXML bytes。

use super::{
    WbxmlError, WbxmlNode, WbxmlValue, CONTENT_FLAG, END, OPAQUE, STR_I, SWITCH_PAGE, TOKEN_MASK,
    WBXML_VERSION,
};

/// 文档头：version 1.3、public id 1 (0x01)、charset UTF-8 (0x6A)、string table 长度 0。
pub const WBXML_HEADER: [u8; 4] = [WBXML_VERSION, 0x01, 0x6A, 0x00];

/// 多字节无符号整数（大端 7-bit 分组，末字节最高位 0，其余为 1）。
pub fn mb_uint(mut n: usize) -> Vec<u8> {
    let mut out = vec![(n & 0x7F) as u8];
    n >>= 7;
    while n != 0 {
        out.push(((n & 0x7F) as u8) | 0x80);
        n >>= 7;
    }
    out.reverse();
    out
}

pub fn write_mb_uint(buf: &mut Vec<u8>, n: usize) {
    buf.extend_from_slice(&mb_uint(n));
}

/// 编码单个根节点（含 4 字节文档头）。
///
/// 文本内容含 NUL 时返回 [`WbxmlError::NulInText`]（STR_I 以 NUL 结尾，写入会破坏边界）。
pub fn encode(node: &WbxmlNode) -> Result<Vec<u8>, WbxmlError> {
    encode_nodes(std::slice::from_ref(node))
}

/// 编码多个根节点（含 4 字节文档头）。任一节点文本含 NUL 时返回错误，不产生部分输出。
pub fn encode_nodes(nodes: &[WbxmlNode]) -> Result<Vec<u8>, WbxmlError> {
    let mut writer = WbxmlWriter::new();
    for node in nodes {
        writer.write_node(node)?;
    }
    Ok(writer.finish())
}

fn validate_text(node: &WbxmlNode) -> Result<(), WbxmlError> {
    if let WbxmlValue::Text(text) = &node.value {
        if text.contains('\0') {
            return Err(WbxmlError::NulInText);
        }
    }
    for child in &node.children {
        validate_text(child)?;
    }
    Ok(())
}

#[derive(Debug, Default)]
pub struct WbxmlWriter {
    body: Vec<u8>,
    page: u8,
}

impl WbxmlWriter {
    pub fn new() -> Self {
        Self {
            body: Vec::new(),
            page: 0,
        }
    }

    /// 写入一个节点及其子树。页不同时自动发 `SWITCH_PAGE <page>`。
    ///
    /// 文本内容含 NUL 时返回 [`WbxmlError::NulInText`]，且不会向内部缓冲写入任何字节
    /// （STR_I 依赖 NUL 终止，写入内嵌 NUL 会截断字符串）。
    pub fn write_node(&mut self, node: &WbxmlNode) -> Result<(), WbxmlError> {
        validate_text(node)?;
        self.write_node_unchecked(node);
        Ok(())
    }

    fn write_node_unchecked(&mut self, node: &WbxmlNode) {
        if node.page != self.page {
            self.body.push(SWITCH_PAGE);
            self.body.push(node.page);
            self.page = node.page;
        }

        let token = node.token & TOKEN_MASK;
        let has_content = node.has_content();
        self.body
            .push(token | if has_content { CONTENT_FLAG } else { 0 });

        match &node.value {
            WbxmlValue::None => {}
            WbxmlValue::Text(text) => {
                self.body.push(STR_I);
                self.body.extend_from_slice(text.as_bytes());
                self.body.push(0);
            }
            WbxmlValue::Opaque(data) => {
                self.body.push(OPAQUE);
                write_mb_uint(&mut self.body, data.len());
                self.body.extend_from_slice(data);
            }
        }

        for child in &node.children {
            self.write_node_unchecked(child);
        }

        if has_content {
            self.body.push(END);
        }
    }

    /// 加上 WBXML 文档头并返回完整字节流。
    pub fn finish(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(WBXML_HEADER.len() + self.body.len());
        out.extend_from_slice(&WBXML_HEADER);
        out.extend_from_slice(&self.body);
        out
    }
}
