//! MS-ASWBXML 1.3 子集编解码（DESIGN.md §4.2）。
//!
//! 纯函数：`decode(&[u8]) -> Result<Vec<WbxmlNode>, WbxmlError>` 与
//! `encode(&WbxmlNode) -> Result<Vec<u8>, WbxmlError>`；无 IO、无全局状态。
#![allow(dead_code)] // P1 脚手架：codec API 由 P2+ 与测试使用。

pub mod reader;
pub mod tokens;
pub mod writer;

#[cfg(test)]
mod tests;

#[allow(unused_imports)] // P1 脚手架：对外 codec API，P2+ 与测试使用
pub use reader::decode;
#[allow(unused_imports)]
pub use writer::{encode, encode_nodes, mb_uint, WbxmlWriter, WBXML_HEADER};

use thiserror::Error;

pub const SWITCH_PAGE: u8 = 0x00;
pub const END: u8 = 0x01;
pub const STR_I: u8 = 0x03;
pub const OPAQUE: u8 = 0xC3;
pub const CONTENT_FLAG: u8 = 0x40;
pub const TOKEN_MASK: u8 = 0x3F;
pub const WBXML_VERSION: u8 = 0x03;
/// 最大嵌套深度，防止恶意/损坏输入导致栈溢出。
pub const MAX_DEPTH: usize = 256;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WbxmlError {
    #[error("unexpected end of WBXML input")]
    UnexpectedEof,

    #[error("unsupported WBXML version: 0x{0:02x}")]
    UnsupportedVersion(u8),

    #[error("unexpected END token")]
    UnexpectedEnd,

    #[error("unterminated STR_I string")]
    UnterminatedString,

    #[error("unexpected content at document level")]
    UnexpectedContent,

    #[error("unsupported WBXML token: 0x{0:02x}")]
    UnsupportedToken(u8),

    #[error("multibyte integer overflow")]
    LengthOverflow,

    #[error("maximum WBXML nesting depth exceeded")]
    DepthExceeded,

    #[error("text content contains NUL byte")]
    NulInText,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum WbxmlValue {
    #[default]
    None,
    Text(String),
    Opaque(Vec<u8>),
}

/// 通用 WBXML DOM 节点。未知 token 保留 `page`/`token`，`name` 为 `None`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WbxmlNode {
    pub page: u8,
    pub token: u8,
    pub name: Option<&'static str>,
    pub value: WbxmlValue,
    pub children: Vec<WbxmlNode>,
}

impl WbxmlNode {
    /// 按 codepage + token 名构造空元素节点。
    ///
    /// 名字必须在 `tokens` 表中存在；写死名字拼错属于编程错误，直接 panic。
    pub fn new(page: u8, name: &'static str) -> Self {
        let token = tokens::lookup(page, name)
            .unwrap_or_else(|| panic!("unknown WBXML token `{name}` on page {page}"));
        Self {
            page,
            token,
            name: Some(name),
            value: WbxmlValue::None,
            children: Vec::new(),
        }
    }

    /// 按数字 token 构造空节点（`name` 查表，未知则为 `None`）。
    pub fn from_token(page: u8, token: u8) -> Self {
        let token = token & TOKEN_MASK;
        Self {
            page,
            token,
            name: tokens::name_for(page, token),
            value: WbxmlValue::None,
            children: Vec::new(),
        }
    }

    /// 带内联字符串内容的元素。
    pub fn text(page: u8, name: &'static str, text: impl Into<String>) -> Self {
        Self {
            value: WbxmlValue::Text(text.into()),
            ..Self::new(page, name)
        }
    }

    /// 带 OPAQUE 二进制内容的元素。
    pub fn opaque(page: u8, name: &'static str, data: impl Into<Vec<u8>>) -> Self {
        Self {
            value: WbxmlValue::Opaque(data.into()),
            ..Self::new(page, name)
        }
    }

    /// 带子元素的元素。
    pub fn with_children(page: u8, name: &'static str, children: Vec<WbxmlNode>) -> Self {
        Self {
            children,
            ..Self::new(page, name)
        }
    }

    /// 追加一个子元素（builder 风格）。
    pub fn child(mut self, child: WbxmlNode) -> Self {
        self.children.push(child);
        self
    }

    /// 追加一个子元素。
    pub fn push(&mut self, child: WbxmlNode) {
        self.children.push(child);
    }

    pub fn has_content(&self) -> bool {
        !matches!(self.value, WbxmlValue::None) || !self.children.is_empty()
    }

    pub fn text_value(&self) -> Option<&str> {
        match &self.value {
            WbxmlValue::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn opaque_value(&self) -> Option<&[u8]> {
        match &self.value {
            WbxmlValue::Opaque(data) => Some(data),
            _ => None,
        }
    }

    /// 深度优先查找第一个匹配 `page + name` 的节点（包含自身）。
    pub fn find(&self, page: u8, name: &str) -> Option<&WbxmlNode> {
        if self.page == page && self.name == Some(name) {
            return Some(self);
        }
        self.children
            .iter()
            .find_map(|child| child.find(page, name))
    }

    /// 深度优查找所有匹配 `page + name` 的节点（包含自身）。
    pub fn find_all(&self, page: u8, name: &str) -> Vec<&WbxmlNode> {
        let mut out = Vec::new();
        self.collect_all(page, name, &mut out);
        out
    }

    fn collect_all<'a>(&'a self, page: u8, name: &str, out: &mut Vec<&'a WbxmlNode>) {
        if self.page == page && self.name == Some(name) {
            out.push(self);
        }
        for child in &self.children {
            child.collect_all(page, name, out);
        }
    }

    /// 只在直接子元素中查找。
    pub fn child_named(&self, page: u8, name: &str) -> Option<&WbxmlNode> {
        self.children
            .iter()
            .find(|child| child.page == page && child.name == Some(name))
    }

    /// 按 `"Page.Name"` 点分路径深度优先查找，例如 `"AirSync.SyncKey"`。
    pub fn find_path(&self, path: &str) -> Option<&WbxmlNode> {
        let (page_name, name) = path.split_once('.')?;
        self.find(tokens::page_number(page_name)?, name)
    }
}
