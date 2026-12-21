//! WBXML bytes → 通用 DOM `WbxmlNode` 树。

use super::{
    tokens, WbxmlError, WbxmlNode, WbxmlValue, CONTENT_FLAG, END, MAX_DEPTH, OPAQUE, STR_I,
    SWITCH_PAGE, TOKEN_MASK, WBXML_VERSION,
};

/// 解析完整 WBXML 文档为节点列表（通常只有一个根节点）。
pub fn decode(data: &[u8]) -> Result<Vec<WbxmlNode>, WbxmlError> {
    WbxmlReader::new(data)?.parse()
}

pub struct WbxmlReader<'a> {
    data: &'a [u8],
    pos: usize,
    page: u8,
}

impl<'a> WbxmlReader<'a> {
    /// 解析 WBXML 文档头：version、public id、charset、string table。
    pub fn new(data: &'a [u8]) -> Result<Self, WbxmlError> {
        let version = *data.first().ok_or(WbxmlError::UnexpectedEof)?;
        if version != WBXML_VERSION {
            return Err(WbxmlError::UnsupportedVersion(version));
        }
        let (_public_id, pos) = read_mb_uint(data, 1)?;
        let (_charset, pos) = read_mb_uint(data, pos)?;
        let (strtbl_len, pos) = read_mb_uint(data, pos)?;
        let pos = pos
            .checked_add(strtbl_len)
            .ok_or(WbxmlError::UnexpectedEof)?;
        if pos > data.len() {
            return Err(WbxmlError::UnexpectedEof);
        }
        Ok(Self { data, pos, page: 0 })
    }

    pub fn parse(mut self) -> Result<Vec<WbxmlNode>, WbxmlError> {
        let mut nodes = Vec::new();
        while let Some(&b) = self.data.get(self.pos) {
            match b {
                SWITCH_PAGE => self.consume_switch_page()?,
                END => return Err(WbxmlError::UnexpectedEnd),
                STR_I | OPAQUE => return Err(WbxmlError::UnexpectedContent),
                b if is_tag_byte(b) => nodes.push(self.parse_element(0)?),
                other => return Err(WbxmlError::UnsupportedToken(other)),
            }
        }
        Ok(nodes)
    }

    fn parse_element(&mut self, depth: usize) -> Result<WbxmlNode, WbxmlError> {
        if depth >= MAX_DEPTH {
            return Err(WbxmlError::DepthExceeded);
        }
        let b = self.read_byte()?;
        let page = self.page;
        let token = b & TOKEN_MASK;
        let has_content = b & CONTENT_FLAG != 0;

        let mut node = WbxmlNode {
            page,
            token,
            name: tokens::name_for(page, token),
            value: WbxmlValue::None,
            children: Vec::new(),
        };
        if !has_content {
            return Ok(node);
        }

        let mut text: Option<String> = None;
        let mut opaque: Option<Vec<u8>> = None;

        loop {
            let b = *self.data.get(self.pos).ok_or(WbxmlError::UnexpectedEof)?;
            match b {
                END => {
                    self.pos += 1;
                    break;
                }
                SWITCH_PAGE => self.consume_switch_page()?,
                STR_I => {
                    self.pos += 1;
                    let fragment = self.read_inline_string()?;
                    // 多个连续 STR_I 片段按顺序拼接。
                    match &mut text {
                        Some(existing) => existing.push_str(&fragment),
                        None => text = Some(fragment),
                    }
                }
                OPAQUE => {
                    self.pos += 1;
                    let (len, pos) = read_mb_uint(self.data, self.pos)?;
                    let end = pos.checked_add(len).ok_or(WbxmlError::UnexpectedEof)?;
                    let payload = self.data.get(pos..end).ok_or(WbxmlError::UnexpectedEof)?;
                    // 正常 WBXML 元素只有一个内容 token；畸形输入若出现多个 OPAQUE，
                    // 当前语义是只保留最后一个（不报错）。
                    opaque = Some(payload.to_vec());
                    self.pos = end;
                }
                b if is_tag_byte(b) => node.children.push(self.parse_element(depth + 1)?),
                other => return Err(WbxmlError::UnsupportedToken(other)),
            }
        }

        // 畸形输入同时出现 STR_I 与 OPAQUE 时，当前语义是 OPAQUE 覆盖 text
        // （opaque 优先、不报错），与正常 WBXML 每个元素只有一种内容 token 的约束无关。
        node.value = if let Some(data) = opaque {
            WbxmlValue::Opaque(data)
        } else if let Some(value) = text {
            WbxmlValue::Text(value)
        } else {
            WbxmlValue::None
        };
        Ok(node)
    }

    fn consume_switch_page(&mut self) -> Result<(), WbxmlError> {
        let page = *self
            .data
            .get(self.pos + 1)
            .ok_or(WbxmlError::UnexpectedEof)?;
        self.page = page;
        self.pos += 2;
        Ok(())
    }

    fn read_byte(&mut self) -> Result<u8, WbxmlError> {
        let b = *self.data.get(self.pos).ok_or(WbxmlError::UnexpectedEof)?;
        self.pos += 1;
        Ok(b)
    }

    fn read_inline_string(&mut self) -> Result<String, WbxmlError> {
        let rest = &self.data[self.pos..];
        let end = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or(WbxmlError::UnterminatedString)?;
        let bytes = &rest[..end];
        self.pos += end + 1;
        // 无效 UTF-8 采用 lossy 替换而不报错，避免单条畸形邮件字符串中断整页解析。
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

/// 元素 token 字节：裸 token（0x05 到 0x3F）或带内容位（0x45 到 0x7F）。
///
/// 全局 token `0x40..=0x44`（EXT_I_0/1/2、PI、LITERAL_C）不是元素 token，
/// 交由调用方落到 `UnsupportedToken`。
fn is_tag_byte(b: u8) -> bool {
    matches!(b, 0x05..=0x3F | 0x45..=0x7F)
}

fn read_mb_uint(data: &[u8], mut pos: usize) -> Result<(usize, usize), WbxmlError> {
    let mut result: usize = 0;
    loop {
        let b = *data.get(pos).ok_or(WbxmlError::UnexpectedEof)?;
        if result > (usize::MAX >> 7) {
            return Err(WbxmlError::LengthOverflow);
        }
        result = (result << 7) | usize::from(b & 0x7F);
        pos += 1;
        if b & 0x80 == 0 {
            return Ok((result, pos));
        }
    }
}
