//! WBXML bytes → 通用 DOM `WbxmlNode` 树。

use super::{
    tokens, WbxmlError, WbxmlNode, WbxmlValue, CONTENT_FLAG, END, MAX_DEPTH, OPAQUE, STR_I,
    SWITCH_PAGE, TOKEN_MASK, WBXML_VERSION,
};

/// 解析完整 WBXML 文档为节点列表（通常只有一个根节点）。
///
/// 默认模式保持既有容错语义：非法 UTF-8 做 lossy 替换，畸形混合内容按既有规则处理。
pub fn decode(data: &[u8]) -> Result<Vec<WbxmlNode>, WbxmlError> {
    WbxmlReader::new(data)?.parse()
}

/// 严格字节保真解码（EML 导出等场景）：拒绝任何非法 UTF-8 的 `STR_I`、同一元素内
/// 混合 `STR_I`/`OPAQUE`、重复 `OPAQUE`、以及 `AirSyncBase:Data` 含子元素。
pub fn decode_strict(data: &[u8]) -> Result<Vec<WbxmlNode>, WbxmlError> {
    WbxmlReader::strict(data)?.parse()
}

pub struct WbxmlReader<'a> {
    data: &'a [u8],
    pos: usize,
    page: u8,
    strict: bool,
}

impl<'a> WbxmlReader<'a> {
    /// 解析 WBXML 文档头：version、public id、charset、string table。
    pub fn new(data: &'a [u8]) -> Result<Self, WbxmlError> {
        Self::with_strict(data, false)
    }

    /// 严格模式：`STR_I` 必须为合法 UTF-8，并拒绝静默丢内容的畸形结构。
    pub fn strict(data: &'a [u8]) -> Result<Self, WbxmlError> {
        Self::with_strict(data, true)
    }

    fn with_strict(data: &'a [u8], strict: bool) -> Result<Self, WbxmlError> {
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
        Ok(Self {
            data,
            pos,
            page: 0,
            strict,
        })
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
        let mut saw_text = false;
        let mut saw_opaque = false;

        loop {
            let b = *self.data.get(self.pos).ok_or(WbxmlError::UnexpectedEof)?;
            match b {
                END => {
                    self.pos += 1;
                    break;
                }
                SWITCH_PAGE => self.consume_switch_page()?,
                STR_I => {
                    if self.strict && saw_opaque {
                        return Err(WbxmlError::MixedStrAndOpaque);
                    }
                    self.pos += 1;
                    let fragment = self.read_inline_string()?;
                    saw_text = true;
                    // 多个连续 STR_I 片段按顺序拼接。
                    match &mut text {
                        Some(existing) => existing.push_str(&fragment),
                        None => text = Some(fragment),
                    }
                }
                OPAQUE => {
                    if self.strict {
                        if saw_text {
                            return Err(WbxmlError::MixedStrAndOpaque);
                        }
                        if saw_opaque {
                            return Err(WbxmlError::DuplicateOpaque);
                        }
                    }
                    self.pos += 1;
                    let (len, pos) = read_mb_uint(self.data, self.pos)?;
                    let end = pos.checked_add(len).ok_or(WbxmlError::UnexpectedEof)?;
                    let payload = self.data.get(pos..end).ok_or(WbxmlError::UnexpectedEof)?;
                    // 正常 WBXML 元素只有一个内容 token；畸形输入若出现多个 OPAQUE，
                    // 默认语义是只保留最后一个（不报错）；严格模式已在上方拒绝。
                    opaque = Some(payload.to_vec());
                    saw_opaque = true;
                    self.pos = end;
                }
                b if is_tag_byte(b) => node.children.push(self.parse_element(depth + 1)?),
                other => return Err(WbxmlError::UnsupportedToken(other)),
            }
        }

        if self.strict
            && node.page == tokens::PAGE_AIRSYNC_BASE
            && node.name == Some("Data")
            && !node.children.is_empty()
        {
            return Err(WbxmlError::DataWithChildren);
        }

        // 畸形输入同时出现 STR_I 与 OPAQUE 时，当前语义是 OPAQUE 覆盖 text
        // （opaque 优先、不报错）；严格模式已在解析内容时拒绝混合。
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
        if self.strict {
            return std::str::from_utf8(bytes)
                .map(str::to_string)
                .map_err(|_| WbxmlError::InvalidUtf8);
        }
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
