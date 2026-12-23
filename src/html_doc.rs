//! 共享 HTML 文档解析层（DESIGN §6.1.2 / P15b）。
//!
//! 纯函数：用 HTML5 DOM 解析器（`scraper` / `html5ever`）把邮件 HTML（或纯文本）
//! 转成内部 AST（`DocAst` / `DocBlock`），供后续 `render/text.rs`、`render/agent.rs`
//! 与 `render/preview.rs` 复用；对外 wire 格式（`eas-blocks-v1`）由 `render/agent.rs`
//! 负责，本模块不产出 JSON 也不产出 HTML。
//!
//! 约定：
//! - 不解析外部/内嵌样式表，只读取元素的行内 `style`（用于强调/颜色摘要与表头判定）；
//! - 剥离 `<style>`/`<script>`/注释/隐藏 preheader（`display:none`/`visibility:hidden`/
//!   `hidden`/`aria-hidden`/`mso-hide:all`）与编辑器 `class`（仅用于引用容器识别）；
//! - 所有进入 AST 的文本都先经 [`sanitize_text`] 清理 C0/C1 控制字符（保留 `\n`/`\t`）；
//! - 表格按展开后的矩形网格处理，带健壮性上限与嵌套表深度上限（详见常量）。

use std::collections::HashSet;

use scraper::node::Node;
use scraper::{ElementRef, Html};

/// 表格展开后最多允许的行数（超出则整表降级为顺序文本块）。
pub const MAX_TABLE_ROWS: usize = 2000;
/// 表格展开后最多允许的列数。
pub const MAX_TABLE_COLS: usize = 200;
/// 表格展开后的单元格总数上限（`rows * cols`）。
pub const MAX_TABLE_CELLS: usize = 100_000;
/// 单个 `rowspan`/`colspan` 的取值上限。
pub const MAX_SPAN: usize = 200;
/// 嵌套表格最大深度：顶层表深度 0，深度 ≤ 3 的嵌套表扁平化进外层单元格。
pub const MAX_TABLE_NEST_DEPTH: usize = 3;
/// 表格合并单元格展开后累计的文本复制字节预算；超限整表降级为顺序文本块，
/// 避免单个大跨度单元格把文本复制成大量 `String` 导致内存膨胀。
pub const MAX_TABLE_EXPANDED_TEXT_BYTES: usize = 16 * 1024 * 1024;

/// 文档 AST（内部结构，非对外 wire schema）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocAst {
    pub blocks: Vec<DocBlock>,
    /// 正文中安全链接，按首次出现顺序去重（按 URL）。
    pub links: Vec<DocLink>,
    /// 正文中内嵌（`cid:`）图片元数据，按首次出现顺序按 content_id 去重。
    pub images: Vec<DocImage>,
    pub warnings: Vec<String>,
}

/// 一个块级元素。所有 block 都可带 `quoted` 表示引用历史；内部保留引用层级。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocBlock {
    pub kind: DocBlockKind,
    /// 是否属于引用历史（块引用/客户端引用容器/`-----原始邮件-----` 之后）。
    pub quoted: bool,
    /// 引用层级（0 表示非引用；内部用于保留嵌套 `<blockquote>` 层级）。
    pub quote_depth: u8,
}

/// 块类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocBlockKind {
    Paragraph { spans: Vec<DocSpan> },
    List { ordered: bool, items: Vec<ListItem> },
    Table(DocTable),
    Image(DocImage),
    Code { text: String },
}

/// 带强调/颜色/链接摘要的行内文本片段。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub code: bool,
    pub color: Option<String>,
    pub background: Option<String>,
    pub link: Option<String>,
}

/// 列表项（内部保留行内样式，序列化时取 [`ListItem::plain_text`]）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListItem {
    pub spans: Vec<DocSpan>,
}

impl ListItem {
    pub fn plain_text(&self) -> String {
        self.spans.iter().map(|span| span.text.as_str()).collect()
    }
}

/// 链接（文本 + URL）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocLink {
    pub text: String,
    pub url: String,
}

/// 图片元数据。`content_id` 已去掉 `cid:` 前缀与尖括号/首尾空白。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocImage {
    /// 原始 `src`（已净化控制字符）。
    pub src: String,
    /// 规范化后的 Content-ID（仅 `cid:` 引用有值）。
    pub content_id: Option<String>,
    pub alt: String,
    /// 文件名提示：优先 `data-filename`/`data-name`/`filename` 属性，
    /// 否则从 `cid:` 本地部分推导（如 `image001.png@...`）；最终名称由附件映射决定。
    pub name: Option<String>,
}

/// 表格块。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocTable {
    /// 表头（单行）；未识别到表头时为空数组（首行保留在 `rows` 中）。
    pub headers: Vec<String>,
    /// 数据行（表头已剔除）。
    pub rows: Vec<Vec<String>>,
    /// 合并源单元格，`row`/`col` 为 0-based（相对数据网格 `rows` 左上角）。
    pub spans: Vec<TableSpan>,
}

/// 表格合并单元格来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableSpan {
    pub row: usize,
    pub col: usize,
    pub rowspan: usize,
    pub colspan: usize,
}

impl DocBlock {
    /// 文本近似（用于测试与纯文本降级；渲染器按需使用 spans）。
    pub fn plain_text(&self) -> String {
        match &self.kind {
            DocBlockKind::Paragraph { spans } => {
                spans.iter().map(|span| span.text.as_str()).collect()
            }
            DocBlockKind::List { items, .. } => items
                .iter()
                .map(|item| item.plain_text())
                .collect::<Vec<_>>()
                .join("\n"),
            DocBlockKind::Table(table) => {
                let mut lines = Vec::new();
                if !table.headers.is_empty() {
                    lines.push(table.headers.join(" "));
                }
                lines.extend(table.rows.iter().map(|row| row.join(" ")));
                lines.join("\n")
            }
            DocBlockKind::Image(image) => image
                .name
                .clone()
                .filter(|name| !name.is_empty())
                .or_else(|| {
                    if image.alt.is_empty() {
                        None
                    } else {
                        Some(image.alt.clone())
                    }
                })
                .unwrap_or_else(|| image.content_id.clone().unwrap_or_default()),
            DocBlockKind::Code { text } => text.clone(),
        }
    }
}

const MAX_OSC_PAYLOAD_CHARS: usize = 4096;
const MAX_CSI_CHARS: usize = 256;

/// 共享文本净化：CRLF/孤立 CR 归一为 LF；剥离 7 位/8 位 CSI/OSC 序列；清理全部
/// C0/C1 控制字符（含 DEL），仅保留 `\n` 与 `\t`。畸形转义序列在非法字节处中止，
/// 保留其后的正文继续扫描。供 AST 解析与后续终端/agent 渲染复用。
pub fn sanitize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' | '\t' => out.push(ch),
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    consume_csi(&mut chars);
                }
                Some(']') => {
                    chars.next();
                    consume_osc(&mut chars);
                }
                _ => {}
            },
            // 8 位 C1 CSI / OSC introducer。
            '\u{009b}' => consume_csi(&mut chars),
            '\u{009d}' => consume_osc(&mut chars),
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

/// 受预算约束的净化：按输入字节上界在分配前计费，超限直接返回 `TextBytes`。
fn sanitize_text_bounded(input: &str, budget: &mut TextBudget) -> Result<String, TableLimit> {
    if input.is_empty() {
        return Ok(String::new());
    }
    if !budget.charge(input.len()) {
        return Err(TableLimit::TextBytes);
    }
    Ok(sanitize_text(input))
}

/// 不分配副本地判断 `sanitize_text(input).trim()` 是否非空，供表格表头判定等
/// 预算之外只做可见性检查的场景使用。
fn sanitize_has_non_whitespace(input: &str) -> bool {
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '\n' | '\t' => {}
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    consume_csi(&mut chars);
                }
                Some(']') => {
                    chars.next();
                    consume_osc(&mut chars);
                }
                _ => {}
            },
            '\u{009b}' => consume_csi(&mut chars),
            '\u{009d}' => consume_osc(&mut chars),
            ch if ch.is_control() || ch.is_whitespace() => {}
            _ => return true,
        }
    }
    false
}

/// CSI 严格状态机：参数字节 0x30..=0x3F → 中间字节 0x20..=0x2F → 终止字节 0x40..=0x7E。
/// 遇到换行/C0/非 ASCII/ST/不合法字节或超长时中止，且不消费该字节，交由主循环保留正文。
/// `MAX_CSI_CHARS` 限制参数/中间字节数（不含终止字节）；恰好 256 个参数字节后仍可正常终止，
/// 第 257 个非终止字节起中止。
fn consume_csi<I: Iterator<Item = char>>(chars: &mut std::iter::Peekable<I>) {
    let mut in_intermediate = false;
    let mut consumed = 0usize;
    while let Some(&ch) = chars.peek() {
        let code = ch as u32;
        if (0x40..=0x7e).contains(&code) {
            chars.next();
            break;
        }
        if consumed >= MAX_CSI_CHARS {
            break;
        }
        if (0x20..=0x2f).contains(&code) {
            in_intermediate = true;
            chars.next();
            consumed += 1;
            continue;
        }
        if !in_intermediate && (0x30..=0x3f).contains(&code) {
            chars.next();
            consumed += 1;
            continue;
        }
        break;
    }
}

/// OSC：到 BEL、7 位 ST (ESC \\) 或 8 位 ST (U+009C) 结束；遇换行/其它控制字符或超过
/// 合理长度上限时中止且不消费当前字节，保留后续正文继续扫描。ESC 只有后接 `\` 才作为
/// ST 消费，否则原样留给主循环继续解析后续转义序列。
fn consume_osc<I: Iterator<Item = char> + Clone>(chars: &mut std::iter::Peekable<I>) {
    let mut consumed = 0usize;
    while let Some(&ch) = chars.peek() {
        match ch {
            '\u{07}' | '\u{009c}' => {
                chars.next();
                break;
            }
            '\u{1b}' => {
                let mut lookahead = chars.clone();
                lookahead.next();
                if lookahead.next() == Some('\\') {
                    chars.next();
                    chars.next();
                }
                break;
            }
            '\n' | '\r' => break,
            c if c.is_control() => break,
            _ => {
                if consumed >= MAX_OSC_PAYLOAD_CHARS {
                    break;
                }
                chars.next();
                consumed += 1;
            }
        }
    }
}

/// 规范化 Content-ID / `cid:` 引用：去首尾空白、可选 `cid:` 前缀、尖括号。
pub fn normalize_content_id(value: &str) -> Option<String> {
    let cleaned = sanitize_text(value);
    let mut s = cleaned.trim();
    if s.get(..4)
        .map(|prefix| prefix.eq_ignore_ascii_case("cid:"))
        .unwrap_or(false)
    {
        s = s[4..].trim();
    }
    let s = s.trim_matches(|ch| ch == '<' || ch == '>').trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// 解析 HTML 文档为 `DocAst`。空 HTML/解析失败时回退 `html_text::html_to_text`。
pub fn parse_html_document(html: &str) -> DocAst {
    parse_html_document_with_table_budget(html, MAX_TABLE_EXPANDED_TEXT_BYTES).0
}

/// 返回 `(DocAst, suppressed)`；`suppressed=true` 表示存在隐藏/噪声/预算抑制内容，
/// 调用方不得再回退纯文本，否则会把被隐藏或截断的内容重新带出。
fn parse_html_document_with_table_budget(html: &str, table_text_budget: usize) -> (DocAst, bool) {
    if html.trim().is_empty() {
        return (
            parse_plain_text(&crate::html_text::html_to_text(html)),
            false,
        );
    }
    let document = Html::parse_document(html);
    let root = document.root_element();
    let body = find_element(root, "body").unwrap_or(root);

    let mut ctx = Ctx::new_with_table_budget(table_text_budget);
    let base_style = TextStyle::default();
    walk_element(body, &mut ctx, &base_style);
    ctx.flush_paragraph();
    let suppressed = ctx.suppressed;
    let mut ast = ctx.into_ast();

    if ast.blocks.is_empty() && !suppressed {
        let text = crate::html_text::html_to_text(html);
        if !text.trim().is_empty() {
            let mut fallback = parse_plain_text(&text);
            ast.blocks.append(&mut fallback.blocks);
            push_warning(
                &mut ast.warnings,
                "HTML 解析结果为空，已回退纯文本".to_string(),
            );
        }
    }
    (ast, suppressed)
}

/// 纯文本正文 → AST：按空行分段，段内保留换行；识别引用分隔符并在分隔符处拆分段落，
/// 分隔符之前保持原状态，分隔符及其后标记 `quoted`。
pub fn parse_plain_text(text: &str) -> DocAst {
    let sanitized = sanitize_text(text);
    let mut ast = DocAst::default();
    let mut quote_after = false;
    let mut current = String::new();

    let flush = |current: &mut String, ast: &mut DocAst, quote_after: &mut bool| {
        let paragraph = current.trim();
        if !paragraph.is_empty() {
            let lines: Vec<&str> = paragraph.split('\n').collect();
            let separator_index = lines.iter().position(|line| is_quote_separator_line(line));
            let push_plain = |content: &str, quoted: bool, ast: &mut DocAst| {
                ast.blocks.push(DocBlock {
                    kind: DocBlockKind::Paragraph {
                        spans: vec![DocSpan {
                            text: content.to_string(),
                            ..DocSpan::default()
                        }],
                    },
                    quoted,
                    quote_depth: if quoted { 1 } else { 0 },
                });
            };
            match separator_index {
                Some(index) => {
                    let before = lines[..index].join("\n");
                    let before = before.trim();
                    if !before.is_empty() {
                        let (quoted, _) = quote_state(*quote_after, 0);
                        push_plain(before, quoted, ast);
                    }
                    *quote_after = true;
                    let quoted_text = lines[index..].join("\n");
                    let quoted_text = quoted_text.trim();
                    if !quoted_text.is_empty() {
                        push_plain(quoted_text, true, ast);
                    }
                }
                None => {
                    let (quoted, _) = quote_state(*quote_after, 0);
                    push_plain(paragraph, quoted, ast);
                }
            }
        }
        current.clear();
    };

    for line in sanitized.split('\n') {
        if line.trim().is_empty() {
            flush(&mut current, &mut ast, &mut quote_after);
        } else {
            if !current.is_empty() {
                current.push('\n');
            }
            current.push_str(line);
        }
    }
    flush(&mut current, &mut ast, &mut quote_after);
    ast
}

/// 统一正文入口：优先非空 HTML；HTML 无有效块且未被隐藏/预算抑制时回退纯文本。
pub fn parse_body(html: Option<&str>, text: Option<&str>) -> DocAst {
    parse_body_with_table_budget(html, text, MAX_TABLE_EXPANDED_TEXT_BYTES)
}

fn parse_body_with_table_budget(
    html: Option<&str>,
    text: Option<&str>,
    table_text_budget: usize,
) -> DocAst {
    if let Some(html) = html {
        if !html.trim().is_empty() {
            let (ast, suppressed) = parse_html_document_with_table_budget(html, table_text_budget);
            if !ast.blocks.is_empty() || suppressed {
                return ast;
            }
            if let Some(text) = text {
                let plain = parse_plain_text(text);
                if !plain.blocks.is_empty() {
                    return plain;
                }
            }
            return ast;
        }
    }
    text.map(parse_plain_text).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 内部状态
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct TextStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    code: bool,
    color: Option<String>,
    background: Option<String>,
    link: Option<String>,
}

impl TextStyle {
    fn to_span(&self, text: String) -> DocSpan {
        DocSpan {
            text,
            bold: self.bold,
            italic: self.italic,
            underline: self.underline,
            strike: self.strike,
            code: self.code,
            color: self.color.clone(),
            background: self.background.clone(),
            link: self.link.clone(),
        }
    }
}

struct AnchorAccum {
    url: String,
    text: String,
}

struct Ctx {
    blocks: Vec<DocBlock>,
    inline: Vec<DocSpan>,
    links: Vec<DocLink>,
    link_urls: HashSet<String>,
    images: Vec<DocImage>,
    image_cids: HashSet<String>,
    warnings: Vec<String>,
    quote_depth: u8,
    quote_after: bool,
    suppressed: bool,
    anchors: Vec<AnchorAccum>,
    table_text_budget_limit: usize,
}

impl Ctx {
    fn new_with_table_budget(table_text_budget_limit: usize) -> Self {
        Ctx {
            blocks: Vec::new(),
            inline: Vec::new(),
            links: Vec::new(),
            link_urls: HashSet::new(),
            images: Vec::new(),
            image_cids: HashSet::new(),
            warnings: Vec::new(),
            quote_depth: 0,
            quote_after: false,
            suppressed: false,
            anchors: Vec::new(),
            table_text_budget_limit,
        }
    }

    fn into_ast(self) -> DocAst {
        DocAst {
            blocks: self.blocks,
            links: self.links,
            images: self.images,
            warnings: self.warnings,
        }
    }

    fn push_block(&mut self, kind: DocBlockKind) {
        let (quoted, quote_depth) = quote_state(self.quote_after, self.quote_depth);
        self.blocks.push(DocBlock {
            kind,
            quoted,
            quote_depth,
        });
    }

    fn flush_paragraph(&mut self) {
        if self.inline.is_empty() {
            return;
        }
        let raw = std::mem::take(&mut self.inline);
        let spans = normalize_spans(raw);
        if spans.is_empty() {
            return;
        }
        let lines = split_spans_by_lines(&spans);
        let separator_index = lines
            .iter()
            .position(|line| is_quote_separator_line(&spans_plain_text(line)));
        if let Some(index) = separator_index {
            let before = normalize_spans(join_spans_lines(&lines[..index]));
            if !before.is_empty() {
                self.push_block(DocBlockKind::Paragraph { spans: before });
            }
            self.quote_after = true;
            let after = normalize_spans(join_spans_lines(&lines[index..]));
            if !after.is_empty() {
                self.push_block(DocBlockKind::Paragraph { spans: after });
            }
        } else {
            self.push_block(DocBlockKind::Paragraph { spans });
        }
    }
}

fn quote_state(quote_after: bool, quote_depth: u8) -> (bool, u8) {
    if quote_depth > 0 {
        (true, quote_depth)
    } else if quote_after {
        (true, 1)
    } else {
        (false, 0)
    }
}

fn push_warning(warnings: &mut Vec<String>, message: String) {
    if !warnings.iter().any(|existing| existing == &message) {
        warnings.push(message);
    }
}

// ---------------------------------------------------------------------------
// 基础工具
// ---------------------------------------------------------------------------

fn find_element<'a>(root: ElementRef<'a>, tag: &str) -> Option<ElementRef<'a>> {
    if root.value().name() == tag {
        return Some(root);
    }
    for child in root.children() {
        if let Some(child_el) = ElementRef::wrap(child) {
            if let Some(found) = find_element(child_el, tag) {
                return Some(found);
            }
        }
    }
    None
}

fn is_noise_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "head"
            | "title"
            | "meta"
            | "link"
            | "base"
            | "noscript"
            | "template"
            | "svg"
            | "math"
            | "iframe"
            | "frame"
            | "frameset"
            | "object"
            | "embed"
            | "applet"
            | "canvas"
    )
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "main"
            | "header"
            | "footer"
            | "aside"
            | "nav"
            | "center"
            | "address"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "dt"
            | "dd"
            | "figure"
            | "figcaption"
            | "form"
            | "fieldset"
            | "legend"
            | "blockquote"
            | "li"
            | "tr"
            | "td"
            | "th"
            | "caption"
            | "details"
            | "summary"
    )
}

#[derive(Debug, Clone, Copy, Default)]
struct InlineStyleFlags {
    display_none: bool,
    mso_hide_all: bool,
    visibility_hidden: Option<bool>,
}

fn is_valid_display_value(value: &str) -> bool {
    matches!(
        value,
        "none"
            | "block"
            | "inline"
            | "inline-block"
            | "flex"
            | "inline-flex"
            | "grid"
            | "inline-grid"
            | "table"
            | "inline-table"
            | "table-row"
            | "table-cell"
            | "table-column"
            | "table-caption"
            | "table-row-group"
            | "table-header-group"
            | "table-footer-group"
            | "list-item"
            | "contents"
            | "flow-root"
            | "ruby"
            | "inherit"
            | "initial"
            | "unset"
            | "revert"
    )
}

/// 逐属性记录最终有效声明：`!important` 优先，同级后者覆盖前者。
fn inline_style_flags(el: ElementRef) -> InlineStyleFlags {
    let mut flags = InlineStyleFlags::default();
    let Some(style) = el.attr("style") else {
        return flags;
    };
    let mut display: Option<(String, bool)> = None;
    let mut mso_hide: Option<(String, bool)> = None;
    let mut visibility_hidden: Option<(bool, bool)> = None;
    for (property, value, important) in parse_inline_style(style) {
        let normalized = value.trim().to_ascii_lowercase();
        match property.as_str() {
            "display" => {
                if is_valid_display_value(&normalized) {
                    set_declaration(&mut display, normalized, important);
                }
            }
            "mso-hide" => {
                if normalized == "all" || normalized == "none" {
                    set_declaration(&mut mso_hide, normalized, important);
                }
            }
            "visibility" => match normalized.as_str() {
                "hidden" | "collapse" => set_declaration(&mut visibility_hidden, true, important),
                "visible" => set_declaration(&mut visibility_hidden, false, important),
                _ => {}
            },
            _ => {}
        }
    }
    flags.display_none = display.map(|(v, _)| v == "none").unwrap_or(false);
    flags.mso_hide_all = mso_hide.map(|(v, _)| v == "all").unwrap_or(false);
    flags.visibility_hidden = visibility_hidden.map(|(hidden, _)| hidden);
    flags
}

/// 单个 CSS 声明槽位：`!important` 声明不可被普通声明覆盖；同级后声明覆盖前者。
fn set_declaration<T>(slot: &mut Option<(T, bool)>, value: T, important: bool) {
    let replace = match slot {
        None => true,
        Some((_, current_important)) => important || !*current_important,
    };
    if replace {
        *slot = Some((value, important));
    }
}

/// 可直接剪枝的隐藏：hidden/aria-hidden、最终 `display:none`、最终 `mso-hide:all`。
/// `visibility` 不在这里剪枝，需通过 `effective_visibility_hidden` 允许后代覆盖。
fn is_hidden(el: ElementRef) -> bool {
    if el.attr("hidden").is_some() {
        return true;
    }
    if el
        .attr("aria-hidden")
        .map(|value| value.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return true;
    }
    let flags = inline_style_flags(el);
    flags.display_none || flags.mso_hide_all
}

/// 沿自身到祖先查找最近一个显式有效的 `visibility` 声明；可被后代 `visibility:visible` 覆盖。
fn effective_visibility_hidden(el: ElementRef) -> bool {
    let mut current = Some(el);
    while let Some(element) = current {
        if let Some(hidden) = inline_style_flags(element).visibility_hidden {
            return hidden;
        }
        current = element.parent().and_then(ElementRef::wrap);
    }
    false
}

/// 解析行内 `style` 为 `(property, value, important)`（属性小写，值去 `!important`
/// 与首尾空白，同时保留声明优先级）。仅用于强调/颜色摘要与表头判定；不作安全净化
/// （预览 HTML 净化在 `render/preview.rs`）。
fn parse_inline_style(style: &str) -> Vec<(String, String, bool)> {
    let mut declarations = Vec::new();
    for part in style.split(';') {
        let Some((property, value)) = part.split_once(':') else {
            continue;
        };
        let property = property.trim().to_ascii_lowercase();
        if property.is_empty() {
            continue;
        }
        let mut value = sanitize_text(value).trim().to_string();
        let mut important = false;
        if value.len() >= 10 {
            let lower = value.to_ascii_lowercase();
            if lower.ends_with("!important") {
                let cut = value.len() - "!important".len();
                value = value[..cut].trim().to_string();
                important = true;
            }
        }
        if value.chars().count() > 128 {
            value = value.chars().take(128).collect();
        }
        declarations.push((property, value, important));
    }
    declarations
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out
}

fn collapse_whitespace_trim_with_capacity(input: &str, capacity: usize) -> String {
    let mut out = String::with_capacity(capacity);
    let mut pending_space = false;
    let mut started = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if started {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
            started = true;
        }
    }
    out
}

fn collapse_whitespace_trim(input: &str) -> String {
    collapse_whitespace_trim_with_capacity(input, input.len())
}

fn collapse_whitespace_trim_len(input: &str) -> usize {
    let mut len = 0usize;
    let mut pending_space = false;
    let mut started = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if started {
                pending_space = true;
            }
        } else {
            if pending_space {
                len += 1;
                pending_space = false;
            }
            len += ch.len_utf8();
            started = true;
        }
    }
    len
}

/// 受预算约束的空白折叠：按折叠后精确长度计费并预留同等容量。
fn collapse_whitespace_trim_bounded(
    input: &str,
    budget: &mut TextBudget,
) -> Result<String, TableLimit> {
    let len = collapse_whitespace_trim_len(input);
    if !budget.charge(len) {
        return Err(TableLimit::TextBytes);
    }
    Ok(collapse_whitespace_trim_with_capacity(input, len))
}

/// 原地折叠空白（复用 `input` 的分配，不新建副本），用于降级路径在折叠副本预算
/// 不足时仍保留已计费 raw 文本。
fn collapse_whitespace_trim_in_place(input: String) -> String {
    let mut bytes = input.into_bytes();
    let mut write = 0usize;
    let mut read = 0usize;
    let mut pending_space = false;
    let mut started = false;
    while read < bytes.len() {
        let first = bytes[read];
        let width = if first < 0x80 {
            1
        } else if first < 0xE0 {
            2
        } else if first < 0xF0 {
            3
        } else {
            4
        };
        let ch = std::str::from_utf8(&bytes[read..read + width])
            .expect("valid utf8")
            .chars()
            .next()
            .expect("char");
        if ch.is_whitespace() {
            if started {
                pending_space = true;
            }
        } else {
            if pending_space {
                bytes[write] = b' ';
                write += 1;
                pending_space = false;
            }
            if write != read {
                bytes.copy_within(read..read + width, write);
            }
            write += width;
            started = true;
        }
        read += width;
    }
    bytes.truncate(write);
    String::from_utf8(bytes).expect("valid utf8")
}

fn safe_url(href: &str) -> Option<String> {
    let cleaned = sanitize_text(href).replace('\t', "");
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        return None;
    }
    let compact: String = cleaned
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace() && !ch.is_control())
        .collect();
    if compact.starts_with("http://")
        || compact.starts_with("https://")
        || compact.starts_with("mailto:")
    {
        Some(cleaned)
    } else {
        None
    }
}

fn is_bold_weight(value: &str) -> Option<bool> {
    let normalized = value.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "bold" | "bolder" => Some(true),
        "normal" | "lighter" => Some(false),
        _ => normalized.parse::<u32>().ok().map(|weight| weight >= 600),
    }
}

fn apply_tag_style(parent: &TextStyle, el: ElementRef) -> TextStyle {
    let tag = el.value().name();
    let mut style = parent.clone();
    match tag {
        "b" | "strong" => style.bold = true,
        "i" | "em" | "cite" | "var" => style.italic = true,
        "u" | "ins" => style.underline = true,
        "s" | "strike" | "del" => style.strike = true,
        "code" | "kbd" | "samp" | "tt" => style.code = true,
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => style.bold = true,
        _ => {}
    }
    if tag == "font" {
        if let Some(color) = el.attr("color") {
            let color = sanitize_text(color).trim().to_ascii_lowercase();
            if !color.is_empty() {
                style.color = Some(color);
            }
        }
    }
    if let Some(raw_style) = el.attr("style") {
        let mut color: Option<(String, bool)> = None;
        let mut background: Option<(String, bool)> = None;
        let mut font_weight: Option<(bool, bool)> = None;
        let mut font_style: Option<(bool, bool)> = None;
        let mut underline: Option<(bool, bool)> = None;
        let mut strike: Option<(bool, bool)> = None;
        for (property, value, important) in parse_inline_style(raw_style) {
            match property.as_str() {
                "color" => {
                    let normalized = collapse_whitespace_trim(&value).to_ascii_lowercase();
                    if !normalized.is_empty()
                        && !matches!(
                            normalized.as_str(),
                            "inherit" | "initial" | "unset" | "currentcolor"
                        )
                    {
                        set_declaration(&mut color, normalized, important);
                    }
                }
                "background-color" => {
                    let normalized = collapse_whitespace_trim(&value).to_ascii_lowercase();
                    set_declaration(&mut background, normalized, important);
                }
                "font-weight" => {
                    if let Some(bold) = is_bold_weight(&value) {
                        set_declaration(&mut font_weight, bold, important);
                    }
                }
                "font-style" => {
                    let normalized = value.trim().to_ascii_lowercase();
                    if normalized == "italic" || normalized == "oblique" {
                        set_declaration(&mut font_style, true, important);
                    } else if normalized == "normal" {
                        set_declaration(&mut font_style, false, important);
                    }
                }
                "text-decoration" | "text-decoration-line" => {
                    let normalized = value.to_ascii_lowercase();
                    if normalized.contains("underline") {
                        set_declaration(&mut underline, true, important);
                    }
                    if normalized.contains("line-through") {
                        set_declaration(&mut strike, true, important);
                    }
                    if normalized.trim() == "none" {
                        set_declaration(&mut underline, false, important);
                        set_declaration(&mut strike, false, important);
                    }
                }
                _ => {}
            }
        }
        if let Some((value, _)) = color {
            style.color = Some(value);
        }
        if let Some((value, _)) = background {
            style.background = if is_visible_color(&value) {
                Some(value)
            } else {
                None
            };
        }
        if let Some((value, _)) = font_weight {
            style.bold = value;
        }
        if let Some((value, _)) = font_style {
            style.italic = value;
        }
        if let Some((value, _)) = underline {
            style.underline = value;
        }
        if let Some((value, _)) = strike {
            style.strike = value;
        }
    }
    style
}

fn is_visible_color(value: &str) -> bool {
    let value = collapse_whitespace_trim(value).to_ascii_lowercase();
    if value.is_empty()
        || matches!(
            value.as_str(),
            "transparent" | "none" | "inherit" | "initial" | "unset" | "currentcolor"
        )
    {
        return false;
    }
    if let Some(hex) = value.strip_prefix('#') {
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        return match hex.len() {
            3 | 6 => true,
            4 => hex.as_bytes()[3] != b'0',
            8 => &hex[6..8] != "00",
            _ => false,
        };
    }
    if let Some(open) = value.find('(') {
        if !value.ends_with(')') || value.find(')') != Some(value.len() - 1) {
            return false;
        }
        let name = &value[..open];
        let args = &value[open + 1..value.len() - 1];
        return match name {
            "rgb" | "rgba" => color_function_visible(args, true, name == "rgba"),
            "hsl" | "hsla" => color_function_visible(args, false, name == "hsla"),
            _ => false,
        };
    }
    is_css_named_color(&value)
}

fn parse_finite_number(token: &str) -> Option<f64> {
    let token = token.trim();
    if token.is_empty()
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.' | b'e' | b'E'))
    {
        return None;
    }
    let value = token.parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

fn parse_color_alpha(token: &str) -> Option<f64> {
    let token = token.trim();
    if let Some(percent) = token.strip_suffix('%') {
        return parse_finite_number(percent).map(|value| value / 100.0);
    }
    parse_finite_number(token)
}

fn parse_hue(token: &str) -> Option<f64> {
    let token = token.trim();
    let (number, factor) = if let Some(value) = token.strip_suffix("deg") {
        (value, 1.0)
    } else if let Some(value) = token.strip_suffix("grad") {
        (value, 0.9)
    } else if let Some(value) = token.strip_suffix("turn") {
        (value, 360.0)
    } else if let Some(value) = token.strip_suffix("rad") {
        (value, 180.0 / std::f64::consts::PI)
    } else {
        (token, 1.0)
    };
    parse_finite_number(number).map(|value| value * factor)
}

fn is_hsl_percentage(token: &str) -> bool {
    token
        .trim()
        .strip_suffix('%')
        .and_then(parse_finite_number)
        .is_some()
}

fn valid_color_channels(is_rgb: bool, channels: &[&str]) -> bool {
    if channels.len() != 3 {
        return false;
    }
    if is_rgb {
        channels.iter().all(|token| {
            let token = token.trim();
            if let Some(percent) = token.strip_suffix('%') {
                parse_finite_number(percent).is_some()
            } else {
                parse_finite_number(token).is_some()
            }
        })
    } else {
        parse_hue(channels[0]).is_some()
            && is_hsl_percentage(channels[1])
            && is_hsl_percentage(channels[2])
    }
}

fn color_function_visible(args: &str, is_rgb: bool, alpha_name: bool) -> bool {
    let args = args.trim();
    if args.is_empty() {
        return false;
    }
    let has_comma = args.contains(',');
    let has_slash = args.contains('/');
    if has_comma && has_slash {
        return false;
    }
    if has_comma {
        let parts: Vec<&str> = args.split(',').map(str::trim).collect();
        let expected = if alpha_name { 4 } else { 3 };
        if parts.len() != expected {
            return false;
        }
        if !valid_color_channels(is_rgb, &parts[..3]) {
            return false;
        }
        let alpha = if expected == 4 {
            match parse_color_alpha(parts[3]) {
                Some(alpha) => alpha,
                None => return false,
            }
        } else {
            1.0
        };
        return alpha > 0.0;
    }
    if has_slash {
        let mut split = args.split('/');
        let (Some(left), Some(right)) = (split.next(), split.next()) else {
            return false;
        };
        if split.next().is_some() {
            return false;
        }
        let channels: Vec<&str> = left.split_whitespace().collect();
        if !valid_color_channels(is_rgb, &channels) {
            return false;
        }
        let alpha_tokens: Vec<&str> = right.split_whitespace().collect();
        if alpha_tokens.len() != 1 {
            return false;
        }
        return parse_color_alpha(alpha_tokens[0])
            .map(|alpha| alpha > 0.0)
            .unwrap_or(false);
    }
    let channels: Vec<&str> = args.split_whitespace().collect();
    valid_color_channels(is_rgb, &channels)
}

fn is_css_named_color(value: &str) -> bool {
    matches!(
        value,
        "aliceblue"
            | "antiquewhite"
            | "aqua"
            | "aquamarine"
            | "azure"
            | "beige"
            | "bisque"
            | "black"
            | "blanchedalmond"
            | "blue"
            | "blueviolet"
            | "brown"
            | "burlywood"
            | "cadetblue"
            | "chartreuse"
            | "chocolate"
            | "coral"
            | "cornflowerblue"
            | "cornsilk"
            | "crimson"
            | "cyan"
            | "darkblue"
            | "darkcyan"
            | "darkgoldenrod"
            | "darkgray"
            | "darkgreen"
            | "darkgrey"
            | "darkkhaki"
            | "darkmagenta"
            | "darkolivegreen"
            | "darkorange"
            | "darkorchid"
            | "darkred"
            | "darksalmon"
            | "darkseagreen"
            | "darkslateblue"
            | "darkslategray"
            | "darkslategrey"
            | "darkturquoise"
            | "darkviolet"
            | "deeppink"
            | "deepskyblue"
            | "dimgray"
            | "dimgrey"
            | "dodgerblue"
            | "firebrick"
            | "floralwhite"
            | "forestgreen"
            | "fuchsia"
            | "gainsboro"
            | "ghostwhite"
            | "gold"
            | "goldenrod"
            | "gray"
            | "green"
            | "greenyellow"
            | "grey"
            | "honeydew"
            | "hotpink"
            | "indianred"
            | "indigo"
            | "ivory"
            | "khaki"
            | "lavender"
            | "lavenderblush"
            | "lawngreen"
            | "lemonchiffon"
            | "lightblue"
            | "lightcoral"
            | "lightcyan"
            | "lightgoldenrodyellow"
            | "lightgray"
            | "lightgreen"
            | "lightgrey"
            | "lightpink"
            | "lightsalmon"
            | "lightseagreen"
            | "lightskyblue"
            | "lightslategray"
            | "lightslategrey"
            | "lightsteelblue"
            | "lightyellow"
            | "lime"
            | "limegreen"
            | "linen"
            | "magenta"
            | "maroon"
            | "mediumaquamarine"
            | "mediumblue"
            | "mediumorchid"
            | "mediumpurple"
            | "mediumseagreen"
            | "mediumslateblue"
            | "mediumspringgreen"
            | "mediumturquoise"
            | "mediumvioletred"
            | "midnightblue"
            | "mintcream"
            | "mistyrose"
            | "moccasin"
            | "navajowhite"
            | "navy"
            | "oldlace"
            | "olive"
            | "olivedrab"
            | "orange"
            | "orangered"
            | "orchid"
            | "palegoldenrod"
            | "palegreen"
            | "paleturquoise"
            | "palevioletred"
            | "papayawhip"
            | "peachpuff"
            | "peru"
            | "pink"
            | "plum"
            | "powderblue"
            | "purple"
            | "rebeccapurple"
            | "red"
            | "rosybrown"
            | "royalblue"
            | "saddlebrown"
            | "salmon"
            | "sandybrown"
            | "seagreen"
            | "seashell"
            | "sienna"
            | "silver"
            | "skyblue"
            | "slateblue"
            | "slategray"
            | "slategrey"
            | "snow"
            | "springgreen"
            | "steelblue"
            | "tan"
            | "teal"
            | "thistle"
            | "tomato"
            | "turquoise"
            | "violet"
            | "wheat"
            | "white"
            | "whitesmoke"
            | "yellow"
            | "yellowgreen"
            | "accentcolor"
            | "accentcolortext"
            | "activetext"
            | "buttonborder"
            | "buttonface"
            | "buttontext"
            | "canvas"
            | "canvastext"
            | "field"
            | "fieldtext"
            | "graytext"
            | "highlight"
            | "highlighttext"
            | "linktext"
            | "mark"
            | "marktext"
            | "selecteditem"
            | "selecteditemtext"
            | "visitedtext"
            | "activeborder"
            | "activecaption"
            | "appworkspace"
            | "background"
            | "buttonhighlight"
            | "buttonshadow"
            | "captiontext"
            | "inactiveborder"
            | "inactivecaption"
            | "inactivecaptiontext"
            | "infobackground"
            | "infotext"
            | "menu"
            | "menutext"
            | "scrollbar"
            | "threeddarkshadow"
            | "threedface"
            | "threedhighlight"
            | "threedlightshadow"
            | "threedshadow"
            | "window"
            | "windowframe"
            | "windowtext"
    )
}

fn is_quote_container(el: ElementRef) -> bool {
    let tag = el.value().name();
    if tag == "blockquote" {
        return true;
    }
    for attr in ["id", "class"] {
        if let Some(value) = el.attr(attr) {
            for token in value.split_whitespace() {
                let token = token.to_ascii_lowercase();
                if token.contains("quote")
                    || token.contains("cite-prefix")
                    || token.contains("rplyfwdmsg")
                    || token.contains("originalmessage")
                    || token.contains("original-message")
                    || token.contains("original_message")
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_quote_separator_line(line: &str) -> bool {
    let lower = line.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let stripped: String = lower
        .chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '-')
        .collect();
    matches!(
        stripped.as_str(),
        "originalmessage" | "originalmail" | "原始邮件" | "原始郵件"
    )
}

// ---------------------------------------------------------------------------
// 行内文本与 span
// ---------------------------------------------------------------------------

fn same_style(a: &DocSpan, b: &DocSpan) -> bool {
    a.bold == b.bold
        && a.italic == b.italic
        && a.underline == b.underline
        && a.strike == b.strike
        && a.code == b.code
        && a.color == b.color
        && a.background == b.background
        && a.link == b.link
}

fn break_span() -> DocSpan {
    DocSpan {
        text: "\n".to_string(),
        ..DocSpan::default()
    }
}

fn push_inline_text(spans: &mut Vec<DocSpan>, style: &TextStyle, raw: &str) {
    let collapsed = collapse_whitespace(&sanitize_text(raw));
    if collapsed.is_empty() {
        return;
    }
    push_span(spans, style.to_span(collapsed));
}

fn push_span(spans: &mut Vec<DocSpan>, span: DocSpan) {
    if span.text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut() {
        if same_style(last, &span) && last.text != "\n" && span.text != "\n" {
            last.text.push_str(&span.text);
            return;
        }
    }
    spans.push(span);
}

fn append_break(spans: &mut Vec<DocSpan>) {
    spans.push(break_span());
}

fn normalize_spans(raw: Vec<DocSpan>) -> Vec<DocSpan> {
    let mut out: Vec<DocSpan> = Vec::new();
    let mut pending_space = false;
    let mut at_line_start = true;
    let mut saw_any = false;

    let push_char = |out: &mut Vec<DocSpan>, style: &DocSpan, ch: char| {
        if let Some(last) = out.last_mut() {
            if same_style(last, style) && last.text != "\n" {
                last.text.push(ch);
                return;
            }
        }
        let mut span = style.clone();
        span.text = ch.to_string();
        out.push(span);
    };

    for span in raw.iter() {
        if span.text == "\n" {
            pending_space = false;
            at_line_start = true;
            if saw_any {
                // 折叠连续空行到最多一个硬换行由原始 br 决定；这里保留每个 br。
                out.push(break_span());
            }
            continue;
        }
        for ch in span.text.chars() {
            if ch == ' ' {
                pending_space = true;
                continue;
            }
            if pending_space {
                if !at_line_start && saw_any {
                    push_char(&mut out, span, ' ');
                }
                pending_space = false;
            }
            push_char(&mut out, span, ch);
            at_line_start = false;
            saw_any = true;
        }
    }

    // 去掉行尾与开头/结尾的换行。
    while matches!(out.last(), Some(span) if span.text == "\n") {
        out.pop();
    }
    while matches!(out.first(), Some(span) if span.text == "\n") {
        out.remove(0);
    }
    out
}

fn spans_plain_text(spans: &[DocSpan]) -> String {
    spans.iter().map(|span| span.text.as_str()).collect()
}

/// 把段落 spans 按硬换行（`<br>`）拆成按行的 span 列表（保留各行样式）。
fn split_spans_by_lines(spans: &[DocSpan]) -> Vec<Vec<DocSpan>> {
    let mut lines: Vec<Vec<DocSpan>> = vec![Vec::new()];
    for span in spans {
        if span.text == "\n" {
            lines.push(Vec::new());
            continue;
        }
        let mut first = true;
        for part in span.text.split('\n') {
            if !first {
                lines.push(Vec::new());
            }
            first = false;
            if !part.is_empty() {
                let mut piece = span.clone();
                piece.text = part.to_string();
                if let Some(line) = lines.last_mut() {
                    line.push(piece);
                }
            }
        }
    }
    lines
}

fn join_spans_lines(lines: &[Vec<DocSpan>]) -> Vec<DocSpan> {
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            out.push(break_span());
        }
        out.extend(line.iter().cloned());
    }
    out
}

// ---------------------------------------------------------------------------
// DOM 遍历：段落 / 列表 / 引用 / 图片 / code
// ---------------------------------------------------------------------------

fn walk_children(el: ElementRef, ctx: &mut Ctx, style: &TextStyle) {
    for child in el.children() {
        match child.value() {
            Node::Text(text) => {
                if effective_visibility_hidden(el) {
                    ctx.suppressed = true;
                    continue;
                }
                let cleaned = sanitize_text(&text.text);
                let collapsed = collapse_whitespace(&cleaned);
                if collapsed.is_empty() {
                    continue;
                }
                for anchor in ctx.anchors.iter_mut() {
                    anchor.text.push_str(&collapsed);
                }
                push_inline_text(&mut ctx.inline, style, &text.text);
            }
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    walk_element(child_el, ctx, style);
                }
            }
            _ => {}
        }
    }
}

fn walk_element(el: ElementRef, ctx: &mut Ctx, style: &TextStyle) {
    let tag = el.value().name();
    if is_hidden(el) {
        ctx.suppressed = true;
        return;
    }
    if is_noise_tag(tag) {
        ctx.suppressed = true;
        return;
    }
    if effective_visibility_hidden(el) {
        // 自身/祖先 visibility 隐藏：不剪枝（允许后代 visibility:visible 覆盖），
        // 但标记存在被抑制内容，避免整页为空时回退纯文本把隐藏内容重新带出。
        ctx.suppressed = true;
    }

    if tag == "br" {
        if !effective_visibility_hidden(el) {
            append_break(&mut ctx.inline);
        }
        return;
    }

    if is_quote_container(el) {
        ctx.flush_paragraph();
        ctx.quote_depth = ctx.quote_depth.saturating_add(1);
        let child_style = apply_tag_style(style, el);
        walk_children(el, ctx, &child_style);
        ctx.flush_paragraph();
        ctx.quote_depth = ctx.quote_depth.saturating_sub(1);
        return;
    }

    match tag {
        "hr" => {
            ctx.flush_paragraph();
        }
        "img" => {
            if !effective_visibility_hidden(el) {
                if let Some(image) = parse_doc_image(el) {
                    if image.content_id.is_some() {
                        ctx.flush_paragraph();
                        record_image(ctx, image.clone());
                        ctx.push_block(DocBlockKind::Image(image));
                    }
                }
            }
        }
        "a" => {
            let href = el.attr("href").and_then(safe_url);
            let child_style = apply_tag_style(style, el);
            let hidden_link = effective_visibility_hidden(el);
            match href {
                Some(url) => {
                    let mut linked_style = child_style;
                    linked_style.link = Some(url.clone());
                    ctx.anchors.push(AnchorAccum {
                        url,
                        text: String::new(),
                    });
                    walk_children(el, ctx, &linked_style);
                    if let Some(anchor) = ctx.anchors.pop() {
                        let text = collapse_whitespace_trim(&anchor.text);
                        if !text.is_empty() || !hidden_link {
                            record_link(ctx, text, anchor.url);
                        }
                    }
                }
                None => walk_children(el, ctx, &child_style),
            }
        }
        "ul" | "ol" => {
            ctx.flush_paragraph();
            handle_list(el, ctx, style, tag == "ol");
            ctx.flush_paragraph();
        }
        "table" => {
            // 不按祖先 visibility 剪枝：后代可声明 visibility:visible 覆盖。
            ctx.flush_paragraph();
            handle_table(el, ctx);
            ctx.flush_paragraph();
        }
        "pre" => {
            ctx.flush_paragraph();
            let text = collect_pre_text(el, ctx);
            if !text.trim().is_empty() {
                ctx.push_block(DocBlockKind::Code { text });
            }
            ctx.flush_paragraph();
        }
        tag if is_block_tag(tag) => {
            ctx.flush_paragraph();
            let child_style = apply_tag_style(style, el);
            walk_children(el, ctx, &child_style);
            ctx.flush_paragraph();
        }
        _ => {
            let child_style = apply_tag_style(style, el);
            walk_children(el, ctx, &child_style);
        }
    }
}

fn collect_pre_text(el: ElementRef, ctx: &mut Ctx) -> String {
    let mut raw = String::new();
    collect_pre_text_into(el, &mut raw, ctx);
    let sanitized = sanitize_text(&raw);
    sanitized
        .trim_matches(|ch| ch == '\n' || ch == '\r')
        .to_string()
}

fn collect_pre_text_into(el: ElementRef, out: &mut String, ctx: &mut Ctx) {
    for child in el.children() {
        match child.value() {
            Node::Text(text) => {
                if effective_visibility_hidden(el) {
                    ctx.suppressed = true;
                    continue;
                }
                out.push_str(&text.text);
            }
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    let tag = child_el.value().name();
                    if is_hidden(child_el) || is_noise_tag(tag) {
                        ctx.suppressed = true;
                        continue;
                    }
                    if tag == "br" {
                        if effective_visibility_hidden(child_el) {
                            ctx.suppressed = true;
                        } else {
                            out.push('\n');
                        }
                    } else if is_block_tag(tag) {
                        if !effective_visibility_hidden(child_el)
                            && !out.is_empty()
                            && !out.ends_with('\n')
                        {
                            out.push('\n');
                        }
                        collect_pre_text_into(child_el, out, ctx);
                    } else {
                        collect_pre_text_into(child_el, out, ctx);
                    }
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 列表
// ---------------------------------------------------------------------------

fn handle_list(el: ElementRef, ctx: &mut Ctx, style: &TextStyle, ordered: bool) {
    let mut items: Vec<ListItem> = Vec::new();
    let mut nested_lists: Vec<(ElementRef, bool)> = Vec::new();
    collect_list_entries(el, ctx, style, &mut items, &mut nested_lists);
    if !items.is_empty() {
        ctx.push_block(DocBlockKind::List { ordered, items });
    }
    for (nested, nested_ordered) in nested_lists {
        handle_list(nested, ctx, style, nested_ordered);
    }
}

fn collect_list_entries<'a>(
    el: ElementRef<'a>,
    ctx: &mut Ctx,
    style: &TextStyle,
    items: &mut Vec<ListItem>,
    nested_lists: &mut Vec<(ElementRef<'a>, bool)>,
) {
    for child in el.children() {
        let Some(child_el) = ElementRef::wrap(child) else {
            // 直接文本节点（畸形列表）忽略空白，非空则作为一个项。
            if let Node::Text(text) = child.value() {
                if effective_visibility_hidden(el) {
                    ctx.suppressed = true;
                    continue;
                }
                let collapsed = collapse_whitespace_trim(&sanitize_text(&text.text));
                if !collapsed.is_empty() {
                    items.push(ListItem {
                        spans: vec![DocSpan {
                            text: collapsed,
                            ..DocSpan::default()
                        }],
                    });
                }
            }
            continue;
        };
        let tag = child_el.value().name();
        if is_hidden(child_el) || is_noise_tag(tag) {
            ctx.suppressed = true;
            continue;
        }
        match tag {
            "li" => {
                let mut spans = Vec::new();
                let item_style = apply_tag_style(style, child_el);
                collect_inline_spans(child_el, ctx, &item_style, &mut spans, nested_lists);
                let spans = normalize_spans(spans);
                if !spans.is_empty() {
                    items.push(ListItem { spans });
                }
            }
            "ul" | "ol" => nested_lists.push((child_el, tag == "ol")),
            _ => {
                // 非 li 包装：继续向下找 li / 嵌套列表。
                collect_list_entries(child_el, ctx, style, items, nested_lists);
            }
        }
    }
}

/// 收集列表项（或内联场景）的行内 spans，跳过嵌套列表并把其元素记入 `nested_lists`。
fn collect_inline_spans<'a>(
    el: ElementRef<'a>,
    ctx: &mut Ctx,
    style: &TextStyle,
    spans: &mut Vec<DocSpan>,
    nested_lists: &mut Vec<(ElementRef<'a>, bool)>,
) {
    for child in el.children() {
        match child.value() {
            Node::Text(text) => {
                if effective_visibility_hidden(el) {
                    ctx.suppressed = true;
                    continue;
                }
                push_inline_text(spans, style, &text.text);
            }
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    let tag = child_el.value().name();
                    if is_hidden(child_el) || is_noise_tag(tag) {
                        ctx.suppressed = true;
                        continue;
                    }
                    let hidden_by_visibility = effective_visibility_hidden(child_el);
                    if hidden_by_visibility {
                        ctx.suppressed = true;
                    }
                    match tag {
                        "ul" | "ol" => nested_lists.push((child_el, tag == "ol")),
                        "br" => {
                            if !hidden_by_visibility {
                                append_break(spans);
                            }
                        }
                        "img" => {
                            if !hidden_by_visibility {
                                if let Some(image) = parse_doc_image(child_el) {
                                    record_image(ctx, image);
                                }
                            }
                        }
                        "table" => {
                            // 与顶层表格共用结构上限、文本预算、降级与 suppressed 处理。
                            handle_inline_table(child_el, ctx, style, spans);
                        }
                        "a" => {
                            let mut child_style = apply_tag_style(style, child_el);
                            let href = child_el.attr("href").and_then(safe_url);
                            if let Some(url) = &href {
                                child_style.link = Some(url.clone());
                            }
                            let start = spans.len();
                            collect_inline_spans(child_el, ctx, &child_style, spans, nested_lists);
                            if let Some(url) = href {
                                let text =
                                    collapse_whitespace_trim(&spans_plain_text(&spans[start..]));
                                if !text.is_empty() || !hidden_by_visibility {
                                    record_link(ctx, text, url);
                                }
                            }
                        }
                        tag if is_block_tag(tag) => {
                            let start = spans.len();
                            let child_style = apply_tag_style(style, child_el);
                            collect_inline_spans(child_el, ctx, &child_style, spans, nested_lists);
                            if spans.len() > start || !hidden_by_visibility {
                                append_break(spans);
                            }
                        }
                        _ => {
                            let child_style = apply_tag_style(style, child_el);
                            collect_inline_spans(child_el, ctx, &child_style, spans, nested_lists);
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// 图片与链接登记
// ---------------------------------------------------------------------------

fn parse_doc_image(el: ElementRef) -> Option<DocImage> {
    let src_raw = el.attr("src")?;
    let src = sanitize_text(src_raw).trim().to_string();
    if src.is_empty() {
        return None;
    }
    let is_cid = src
        .get(..4)
        .map(|prefix| prefix.eq_ignore_ascii_case("cid:"))
        .unwrap_or(false);
    let content_id = if is_cid {
        normalize_content_id(&src)
    } else {
        None
    };
    let alt = sanitize_text(el.attr("alt").unwrap_or(""))
        .trim()
        .to_string();
    let name = image_name_hint(el, content_id.as_deref());
    Some(DocImage {
        src,
        content_id,
        alt,
        name,
    })
}

fn image_name_hint(el: ElementRef, content_id: Option<&str>) -> Option<String> {
    for attr in ["data-filename", "data-name", "filename"] {
        if let Some(value) = el.attr(attr) {
            let cleaned = sanitize_text(value).trim().to_string();
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    let cid = content_id?;
    let local = cid.split('@').next().unwrap_or(cid);
    if local.contains('.') && !local.chars().any(char::is_whitespace) && local.len() <= 128 {
        Some(local.to_string())
    } else {
        None
    }
}

fn record_link(ctx: &mut Ctx, text: String, url: String) {
    if ctx.link_urls.insert(url.clone()) {
        ctx.links.push(DocLink { text, url });
    }
}

fn record_image(ctx: &mut Ctx, image: DocImage) {
    let Some(cid) = image.content_id.clone() else {
        return;
    };
    if ctx.image_cids.insert(cid) {
        ctx.images.push(image);
    }
}

// ---------------------------------------------------------------------------
// 表格
// ---------------------------------------------------------------------------

/// 表格文本复制预算：贯穿单元格提取、嵌套表展平、外层网格克隆与降级路径，
/// 在每次追加/克隆前累计检查，超限即提前中止并降级。
struct TextBudget {
    limit: usize,
    used: usize,
}

impl TextBudget {
    fn new(limit: usize) -> Self {
        TextBudget { limit, used: 0 }
    }

    fn charge(&mut self, bytes: usize) -> bool {
        match self.used.checked_add(bytes) {
            Some(total) if total <= self.limit => {
                self.used = total;
                true
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TableLimit {
    Rows,
    Cols,
    Cells,
    TextBytes,
}

impl TableLimit {
    fn message(self) -> String {
        match self {
            TableLimit::Rows => {
                format!("表格超过上限（行数 > {}），已降级为文本", MAX_TABLE_ROWS)
            }
            TableLimit::Cols => {
                format!("表格超过上限（列数 > {}），已降级为文本", MAX_TABLE_COLS)
            }
            TableLimit::Cells => format!(
                "表格超过上限（展开后单元格数 > {}），已降级为文本",
                MAX_TABLE_CELLS
            ),
            TableLimit::TextBytes => format!(
                "表格展开文本字节超过上限（> {}），已降级为文本",
                MAX_TABLE_EXPANDED_TEXT_BYTES
            ),
        }
    }
}

struct GridOutcome {
    grid: Vec<Vec<String>>,
    header_rows: usize,
    spans: Vec<TableSpan>,
}

struct BuiltTable {
    grid: Vec<Vec<String>>,
    header_rows: usize,
    headers: Vec<String>,
    spans: Vec<TableSpan>,
}

impl BuiltTable {
    fn has_text(&self) -> bool {
        self.grid
            .iter()
            .any(|row| row.iter().any(|cell| !cell.is_empty()))
    }

    fn into_doc_table(mut self) -> DocTable {
        let rows = if self.header_rows <= self.grid.len() {
            self.grid.split_off(self.header_rows)
        } else {
            Vec::new()
        };
        DocTable {
            headers: self.headers,
            rows,
            spans: self.spans,
        }
    }
}

struct CellPlan<'a> {
    row: usize,
    col: usize,
    rowspan: usize,
    colspan: usize,
    is_th: bool,
    el: ElementRef<'a>,
}

/// 顶层表格与列表内表格共用的构建入口：统一执行结构上限、文本预算与表头复制预算。
fn build_table_content(
    table: ElementRef,
    depth: usize,
    ctx: &mut Ctx,
    budget: &mut TextBudget,
) -> Result<Option<BuiltTable>, TableLimit> {
    let Some(outcome) = build_table_grid(table, depth, ctx, budget)? else {
        return Ok(None);
    };
    let headers = compute_headers(&outcome.grid, outcome.header_rows, budget)?;
    Ok(Some(BuiltTable {
        grid: outcome.grid,
        header_rows: outcome.header_rows,
        headers,
        spans: outcome.spans,
    }))
}

fn handle_table(el: ElementRef, ctx: &mut Ctx) {
    let hidden_by_visibility = effective_visibility_hidden(el);
    if hidden_by_visibility {
        ctx.suppressed = true;
    }
    let mut budget = TextBudget::new(ctx.table_text_budget_limit);
    match build_table_content(el, 0, ctx, &mut budget) {
        Ok(Some(built)) => {
            // 完全隐藏（无 visibility:visible 后代）的表格不生成空表块。
            if hidden_by_visibility && !built.has_text() {
                ctx.suppressed = true;
            } else {
                let table = built.into_doc_table();
                ctx.push_block(DocBlockKind::Table(table));
            }
            collect_table_media_bounded(el, ctx, &mut budget);
        }
        Ok(None) => {}
        Err(limit) => {
            let row_texts = degrade_table_rows(el, ctx, limit);
            for text in row_texts {
                ctx.push_block(DocBlockKind::Paragraph {
                    spans: vec![DocSpan {
                        text,
                        ..DocSpan::default()
                    }],
                });
            }
        }
    }
}

/// 列表项内表格：与顶层表格共用结构上限、预算降级与 suppressed；文本以行内 spans 输出。
fn handle_inline_table(el: ElementRef, ctx: &mut Ctx, style: &TextStyle, spans: &mut Vec<DocSpan>) {
    let hidden_by_visibility = effective_visibility_hidden(el);
    if hidden_by_visibility {
        ctx.suppressed = true;
    }
    let mut budget = TextBudget::new(ctx.table_text_budget_limit);
    match build_table_content(el, 0, ctx, &mut budget) {
        Ok(Some(built)) => {
            let mut flat = String::new();
            if flatten_grid_rows_bounded(&built.grid, &mut flat, &mut budget).is_ok() {
                if !flat.is_empty() {
                    push_inline_text(spans, style, &flat);
                }
                collect_table_media_bounded(el, ctx, &mut budget);
            } else {
                let row_texts = degrade_table_rows(el, ctx, TableLimit::TextBytes);
                let joined = row_texts.join(" ");
                if !joined.is_empty() {
                    push_inline_text(spans, style, &joined);
                }
            }
        }
        Ok(None) => {}
        Err(limit) => {
            let row_texts = degrade_table_rows(el, ctx, limit);
            let joined = row_texts.join(" ");
            if !joined.is_empty() {
                push_inline_text(spans, style, &joined);
            }
        }
    }
}

/// 降级为逐行文本；保留已计费 partial raw，并用原地折叠避免二次分配超预算时丢光文本。
fn degrade_table_rows(el: ElementRef, ctx: &mut Ctx, limit: TableLimit) -> Vec<String> {
    push_warning(&mut ctx.warnings, limit.message());
    // 一旦走降级，无论是否触发截断，都禁止整页纯文本回退绕过隐藏/预算抑制。
    ctx.suppressed = true;
    let mut degrade_budget = TextBudget::new(ctx.table_text_budget_limit);
    let rows = collect_table_rows(el, ctx);
    let mut row_texts = Vec::new();
    let mut degrade_budget_hit = false;
    'rows: for (tr, _) in rows {
        let mut cells: Vec<String> = Vec::new();
        for child in tr.children() {
            let Some(cell) = ElementRef::wrap(child) else {
                continue;
            };
            let tag = cell.value().name();
            if tag != "td" && tag != "th" {
                continue;
            }
            if is_hidden(cell) {
                ctx.suppressed = true;
                continue;
            }
            let mut raw = String::new();
            let mut hit = walk_cell_children(cell, 0, ctx, &mut raw, &mut degrade_budget).is_err();
            let text = match collapse_whitespace_trim_bounded(&raw, &mut degrade_budget) {
                Ok(text) => text,
                Err(_) => {
                    hit = true;
                    collapse_whitespace_trim_in_place(raw)
                }
            };
            if !text.is_empty() {
                cells.push(text);
            }
            if hit {
                degrade_budget_hit = true;
                break;
            }
        }
        if !cells.is_empty() {
            let row_text = if cells.len() == 1 {
                cells.pop().unwrap_or_default()
            } else {
                let join_len = cells
                    .iter()
                    .map(String::len)
                    .sum::<usize>()
                    .saturating_add(cells.len() - 1);
                if degrade_budget.charge(join_len) {
                    let joined = cells.join(" ");
                    match collapse_whitespace_trim_bounded(&joined, &mut degrade_budget) {
                        Ok(text) => text,
                        Err(_) => {
                            degrade_budget_hit = true;
                            collapse_whitespace_trim_in_place(joined)
                        }
                    }
                } else {
                    degrade_budget_hit = true;
                    cells.into_iter().next().unwrap_or_default()
                }
            };
            if !row_text.is_empty() {
                row_texts.push(row_text);
            }
        }
        if degrade_budget_hit {
            break 'rows;
        }
    }
    if degrade_budget_hit {
        push_warning(&mut ctx.warnings, TableLimit::TextBytes.message());
    }
    collect_table_media_bounded(el, ctx, &mut degrade_budget);
    row_texts
}

fn collect_table_rows<'a>(table: ElementRef<'a>, ctx: &mut Ctx) -> Vec<(ElementRef<'a>, bool)> {
    let mut header_rows = Vec::new();
    let mut body_rows = Vec::new();
    collect_table_rows_rec(table, false, &mut header_rows, &mut body_rows, ctx);
    header_rows.extend(body_rows);
    header_rows
}

fn collect_table_rows_rec<'a>(
    el: ElementRef<'a>,
    in_thead: bool,
    header_rows: &mut Vec<(ElementRef<'a>, bool)>,
    body_rows: &mut Vec<(ElementRef<'a>, bool)>,
    ctx: &mut Ctx,
) {
    for child in el.children() {
        let Some(child_el) = ElementRef::wrap(child) else {
            continue;
        };
        let tag = child_el.value().name();
        if is_hidden(child_el) || is_noise_tag(tag) {
            ctx.suppressed = true;
            continue;
        }
        match tag {
            "tr" => {
                if in_thead {
                    header_rows.push((child_el, true));
                } else {
                    body_rows.push((child_el, false));
                }
            }
            "thead" => collect_table_rows_rec(child_el, true, header_rows, body_rows, ctx),
            "tbody" | "tfoot" => {
                collect_table_rows_rec(child_el, false, header_rows, body_rows, ctx)
            }
            "caption" | "colgroup" | "col" | "table" => {}
            _ => {}
        }
    }
}

fn parse_span_attribute(el: ElementRef, attr: &str, ctx: &mut Ctx) -> usize {
    let Some(raw) = el.attr(attr) else {
        return 1;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 1;
    }
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return 1;
    }
    // 手动饱和解析：避免超 i64::MAX 被当非法值，也避免 32 位平台 as usize 截断。
    let mut value: usize = 0;
    for byte in digits.bytes() {
        value = value
            .saturating_mul(10)
            .saturating_add((byte - b'0') as usize);
        if value > MAX_SPAN {
            value = MAX_SPAN + 1;
            break;
        }
    }
    if value == 0 {
        return 1;
    }
    if value > MAX_SPAN {
        push_warning(
            &mut ctx.warnings,
            format!(
                "表格 {attr} 超过 MAX_SPAN={}，已截断为 {}",
                MAX_SPAN, MAX_SPAN
            ),
        );
        MAX_SPAN
    } else {
        value
    }
}

/// 在 `row_occupancy` 中从 `from` 起查找第一段连续 `colspan` 个空闲列的起始列。
fn find_free_span_from(row_occupancy: &[bool], from: usize, colspan: usize) -> Option<usize> {
    if colspan == 0 || colspan > row_occupancy.len() {
        return None;
    }
    let max_start = row_occupancy.len() - colspan;
    let mut start = from;
    while start <= max_start {
        if !row_occupancy[start..start + colspan]
            .iter()
            .any(|occupied| *occupied)
        {
            return Some(start);
        }
        start += 1;
    }
    None
}

fn build_table_grid(
    table: ElementRef,
    depth: usize,
    ctx: &mut Ctx,
    budget: &mut TextBudget,
) -> Result<Option<GridOutcome>, TableLimit> {
    let rows = collect_table_rows(table, ctx);
    if rows.is_empty() {
        return Ok(None);
    }
    if rows.len() > MAX_TABLE_ROWS {
        return Err(TableLimit::Rows);
    }
    let row_count = rows.len();
    let mut occupancy = vec![vec![false; MAX_TABLE_COLS]; row_count];
    let mut plans: Vec<CellPlan> = Vec::new();
    let mut max_cols = 0usize;

    for (row_index, (tr, _in_thead)) in rows.iter().enumerate() {
        let mut col = 0usize;
        for child in tr.children() {
            let Some(cell) = ElementRef::wrap(child) else {
                continue;
            };
            let tag = cell.value().name();
            if tag != "td" && tag != "th" {
                continue;
            }
            if is_hidden(cell) {
                ctx.suppressed = true;
                continue;
            }
            let rowspan_raw = parse_span_attribute(cell, "rowspan", ctx);
            let colspan_raw = parse_span_attribute(cell, "colspan", ctx);
            let rowspan = rowspan_raw.min(row_count - row_index).max(1);
            let colspan = colspan_raw;
            let start_col =
                find_free_span_from(&occupancy[row_index], col, colspan).ok_or(TableLimit::Cols)?;
            let new_max_cols = max_cols.max(start_col + colspan);
            if row_count.saturating_mul(new_max_cols) > MAX_TABLE_CELLS {
                return Err(TableLimit::Cells);
            }
            for row_occ in occupancy.iter_mut().skip(row_index).take(rowspan) {
                for slot in row_occ.iter_mut().skip(start_col).take(colspan) {
                    *slot = true;
                }
            }
            plans.push(CellPlan {
                row: row_index,
                col: start_col,
                rowspan,
                colspan,
                is_th: tag == "th",
                el: cell,
            });
            col = start_col + colspan;
            max_cols = new_max_cols;
        }
    }

    if max_cols == 0 {
        return Ok(None);
    }

    let header_rows = determine_header_rows(&rows, &plans, row_count);

    let mut grid = vec![vec![String::new(); max_cols]; row_count];
    for plan in &plans {
        let text = extract_cell_text_with_budget(plan.el, depth, ctx, budget)?;
        for row_cells in grid.iter_mut().skip(plan.row).take(plan.rowspan) {
            for slot in row_cells.iter_mut().skip(plan.col).take(plan.colspan) {
                if !budget.charge(text.len()) {
                    return Err(TableLimit::TextBytes);
                }
                *slot = text.clone();
            }
        }
    }

    let mut spans = Vec::new();
    for plan in &plans {
        if plan.row >= header_rows && (plan.rowspan > 1 || plan.colspan > 1) {
            spans.push(TableSpan {
                row: plan.row - header_rows,
                col: plan.col,
                rowspan: plan.rowspan,
                colspan: plan.colspan,
            });
        }
    }

    Ok(Some(GridOutcome {
        grid,
        header_rows,
        spans,
    }))
}

fn determine_header_rows(
    rows: &[(ElementRef, bool)],
    plans: &[CellPlan],
    row_count: usize,
) -> usize {
    let thead_rows = rows.iter().take_while(|(_, in_thead)| *in_thead).count();
    if thead_rows > 0 {
        return thead_rows;
    }
    if row_count == 0 {
        return 0;
    }
    let first_row: Vec<&CellPlan> = plans.iter().filter(|plan| plan.row == 0).collect();
    if first_row.is_empty() {
        return 0;
    }
    if first_row.iter().all(|plan| plan.is_th) {
        return 1;
    }
    if first_row.iter().all(|plan| cell_all_bold(plan.el)) {
        return 1;
    }
    let first_bg = cell_background(first_row[0].el);
    if first_bg.is_some()
        && first_row
            .iter()
            .all(|plan| cell_background(plan.el) == first_bg)
    {
        return 1;
    }
    0
}

fn cell_background(cell: ElementRef) -> Option<String> {
    let style = cell.attr("style")?;
    let mut last: Option<(String, bool)> = None;
    for (property, value, important) in parse_inline_style(style) {
        if property == "background-color" {
            let normalized = collapse_whitespace_trim(&value).to_ascii_lowercase();
            set_declaration(&mut last, normalized, important);
        }
    }
    last.map(|(value, _)| value)
        .filter(|value| is_visible_color(value))
}

fn cell_all_bold(cell: ElementRef) -> bool {
    let base_bold = cell_style_bold(cell).unwrap_or(false);
    let mut saw_text = false;
    let mut all_bold = true;
    check_all_bold_children(cell, base_bold, &mut saw_text, &mut all_bold);
    saw_text && all_bold
}

fn cell_style_bold(el: ElementRef) -> Option<bool> {
    let style = el.attr("style")?;
    let mut bold: Option<(bool, bool)> = None;
    for (property, value, important) in parse_inline_style(style) {
        if property == "font-weight" {
            if let Some(value) = is_bold_weight(&value) {
                set_declaration(&mut bold, value, important);
            }
        }
    }
    bold.map(|(value, _)| value)
}

fn check_all_bold_children(
    el: ElementRef,
    inherited_bold: bool,
    saw_text: &mut bool,
    all_bold: &mut bool,
) {
    if !*all_bold {
        return;
    }
    for child in el.children() {
        match child.value() {
            Node::Text(text) => {
                if sanitize_has_non_whitespace(&text.text) {
                    *saw_text = true;
                    if !inherited_bold {
                        *all_bold = false;
                        return;
                    }
                }
            }
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    let tag = child_el.value().name();
                    if is_hidden(child_el) || is_noise_tag(tag) {
                        continue;
                    }
                    let mut bold = inherited_bold;
                    if tag == "b" || tag == "strong" {
                        bold = true;
                    }
                    if let Some(style_bold) = cell_style_bold(child_el) {
                        bold = style_bold;
                    }
                    check_all_bold_children(child_el, bold, saw_text, all_bold);
                }
            }
            _ => {}
        }
    }
}

fn compute_headers(
    grid: &[Vec<String>],
    header_rows: usize,
    budget: &mut TextBudget,
) -> Result<Vec<String>, TableLimit> {
    if header_rows == 0 || grid.is_empty() {
        return Ok(Vec::new());
    }
    let cols = grid[0].len();
    let mut headers = Vec::with_capacity(cols);
    for col in 0..cols {
        let mut parts: Vec<&str> = Vec::new();
        for row in grid.iter().take(header_rows.min(grid.len())) {
            let text = row.get(col).map(String::as_str).unwrap_or("");
            if text.is_empty() {
                continue;
            }
            if parts.contains(&text) {
                continue;
            }
            parts.push(text);
        }
        let joined_len = if parts.is_empty() {
            0
        } else {
            let text_len: usize = parts.iter().map(|part| part.len()).sum();
            text_len.saturating_add(parts.len().saturating_sub(1).saturating_mul(3))
        };
        if !budget.charge(joined_len) {
            return Err(TableLimit::TextBytes);
        }
        headers.push(parts.join(" / "));
    }
    Ok(headers)
}

fn append_bounded(out: &mut String, budget: &mut TextBudget, text: &str) -> Result<(), TableLimit> {
    if text.is_empty() {
        return Ok(());
    }
    if !budget.charge(text.len()) {
        return Err(TableLimit::TextBytes);
    }
    out.push_str(text);
    Ok(())
}

fn push_separator_space_bounded(
    out: &mut String,
    budget: &mut TextBudget,
) -> Result<(), TableLimit> {
    if !out.is_empty() && !out.chars().last().map(char::is_whitespace).unwrap_or(false) {
        append_bounded(out, budget, " ")?;
    }
    Ok(())
}

fn flatten_grid_rows_bounded(
    grid: &[Vec<String>],
    out: &mut String,
    budget: &mut TextBudget,
) -> Result<(), TableLimit> {
    for row in grid {
        for cell in row {
            if !cell.is_empty() {
                push_separator_space_bounded(out, budget)?;
                append_bounded(out, budget, cell)?;
            }
        }
    }
    Ok(())
}

fn extract_cell_text_with_budget(
    el: ElementRef,
    table_depth: usize,
    ctx: &mut Ctx,
    budget: &mut TextBudget,
) -> Result<String, TableLimit> {
    if is_hidden(el) {
        ctx.suppressed = true;
        return Ok(String::new());
    }
    let mut out = String::new();
    walk_cell_children(el, table_depth, ctx, &mut out, budget)?;
    collapse_whitespace_trim_bounded(&out, budget)
}

fn walk_cell_children(
    el: ElementRef,
    table_depth: usize,
    ctx: &mut Ctx,
    out: &mut String,
    budget: &mut TextBudget,
) -> Result<(), TableLimit> {
    for child in el.children() {
        match child.value() {
            Node::Text(text) => {
                if effective_visibility_hidden(el) {
                    ctx.suppressed = true;
                    continue;
                }
                let cleaned = sanitize_text_bounded(&text.text, budget)?;
                if !cleaned.is_empty() {
                    append_bounded(out, budget, &cleaned)?;
                }
            }
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    let tag = child_el.value().name();
                    if is_hidden(child_el) || is_noise_tag(tag) {
                        ctx.suppressed = true;
                        continue;
                    }
                    if effective_visibility_hidden(child_el) {
                        ctx.suppressed = true;
                    }
                    match tag {
                        "br" => {
                            if !effective_visibility_hidden(child_el) {
                                append_bounded(out, budget, " ")?;
                            }
                        }
                        "table" => {
                            // 不按祖先 visibility 剪枝：递归提取可见后代并过滤完全隐藏结果。
                            let nested_depth = table_depth + 1;
                            if nested_depth > MAX_TABLE_NEST_DEPTH {
                                push_warning(
                                    &mut ctx.warnings,
                                    format!(
                                        "嵌套表格深度超过 MAX_TABLE_NEST_DEPTH={}，已按纯文本摊平",
                                        MAX_TABLE_NEST_DEPTH
                                    ),
                                );
                                append_plain_table_fallback(child_el, out, budget, ctx)?;
                            } else {
                                match build_table_grid(child_el, nested_depth, ctx, budget) {
                                    Ok(Some(nested)) => {
                                        let has_text = nested
                                            .grid
                                            .iter()
                                            .any(|row| row.iter().any(|cell| !cell.is_empty()));
                                        if has_text {
                                            flatten_grid_rows_bounded(&nested.grid, out, budget)?;
                                            push_separator_space_bounded(out, budget)?;
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(TableLimit::TextBytes) => {
                                        return Err(TableLimit::TextBytes)
                                    }
                                    Err(_) => {
                                        push_warning(
                                            &mut ctx.warnings,
                                            "嵌套表格超过上限，已按纯文本摊平".to_string(),
                                        );
                                        append_plain_table_fallback(child_el, out, budget, ctx)?;
                                    }
                                }
                            }
                        }
                        "p" | "div" | "li" | "tr" | "td" | "th" | "section" | "article"
                        | "header" | "footer" | "blockquote" | "pre" | "ul" | "ol" | "h1"
                        | "h2" | "h3" | "h4" | "h5" | "h6" => {
                            let visible = !effective_visibility_hidden(child_el);
                            if visible {
                                append_bounded(out, budget, " ")?;
                            }
                            walk_cell_children(child_el, table_depth, ctx, out, budget)?;
                            if visible {
                                append_bounded(out, budget, " ")?;
                            }
                        }
                        _ => walk_cell_children(child_el, table_depth, ctx, out, budget)?,
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn append_plain_table_fallback(
    el: ElementRef,
    out: &mut String,
    budget: &mut TextBudget,
    ctx: &mut Ctx,
) -> Result<(), TableLimit> {
    let before = out.len();
    let appended = append_plain_text_bounded_count(el, out, budget, ctx)?;
    if appended == 0 {
        return Ok(());
    }
    let needs_leading = before > 0
        && !out[..before]
            .chars()
            .last()
            .map(char::is_whitespace)
            .unwrap_or(false);
    if needs_leading {
        if !budget.charge(1) {
            return Err(TableLimit::TextBytes);
        }
        out.insert(before, ' ');
    }
    push_separator_space_bounded(out, budget)?;
    Ok(())
}

fn append_plain_text_bounded(
    el: ElementRef,
    out: &mut String,
    budget: &mut TextBudget,
    ctx: &mut Ctx,
) -> Result<(), TableLimit> {
    append_plain_text_bounded_count(el, out, budget, ctx).map(|_| ())
}

fn append_plain_text_bounded_count(
    el: ElementRef,
    out: &mut String,
    budget: &mut TextBudget,
    ctx: &mut Ctx,
) -> Result<usize, TableLimit> {
    let mut appended = 0usize;
    for child in el.children() {
        match child.value() {
            Node::Text(text) => {
                if effective_visibility_hidden(el) {
                    ctx.suppressed = true;
                    continue;
                }
                let cleaned = sanitize_text_bounded(&text.text, budget)?;
                if !cleaned.is_empty() {
                    append_bounded(out, budget, &cleaned)?;
                    appended += cleaned.len();
                }
            }
            Node::Element(_) => {
                if let Some(child_el) = ElementRef::wrap(child) {
                    let tag = child_el.value().name();
                    if is_hidden(child_el) || is_noise_tag(tag) {
                        ctx.suppressed = true;
                        continue;
                    }
                    if (tag == "br" || is_block_tag(tag)) && !effective_visibility_hidden(child_el)
                    {
                        append_bounded(out, budget, " ")?;
                        appended += 1;
                    }
                    appended += append_plain_text_bounded_count(child_el, out, budget, ctx)?;
                }
            }
            _ => {}
        }
    }
    Ok(appended)
}

fn collect_table_media_bounded(el: ElementRef, ctx: &mut Ctx, budget: &mut TextBudget) {
    let mut truncated = false;
    collect_table_media_rec(el, ctx, budget, &mut truncated);
    if truncated {
        push_warning(
            &mut ctx.warnings,
            "表格链接文本超过展开文本上限，已跳过部分链接文本".to_string(),
        );
    }
}

fn collect_table_media_rec(
    el: ElementRef,
    ctx: &mut Ctx,
    budget: &mut TextBudget,
    truncated: &mut bool,
) {
    for child in el.children() {
        let Some(child_el) = ElementRef::wrap(child) else {
            continue;
        };
        let tag = child_el.value().name();
        if is_hidden(child_el) || is_noise_tag(tag) {
            ctx.suppressed = true;
            continue;
        }
        if tag == "img" {
            if !effective_visibility_hidden(child_el) {
                if let Some(image) = parse_doc_image(child_el) {
                    record_image(ctx, image);
                }
            }
            continue;
        }
        if tag == "a" {
            if let Some(url) = child_el.attr("href").and_then(safe_url) {
                let mut raw = String::new();
                let mut outcome = append_plain_text_bounded(child_el, &mut raw, budget, ctx)
                    .and_then(|()| collapse_whitespace_trim_bounded(&raw, budget));
                if matches!(&outcome, Ok(text) if !text.is_empty() && !budget.charge(text.len())) {
                    outcome = Err(TableLimit::TextBytes);
                }
                match outcome {
                    Ok(text) => {
                        if !text.is_empty() || !effective_visibility_hidden(child_el) {
                            record_link(ctx, text, url);
                        }
                    }
                    Err(TableLimit::TextBytes) => *truncated = true,
                    Err(_) => {}
                }
            }
        }
        collect_table_media_rec(child_el, ctx, budget, truncated);
    }
}

// ---------------------------------------------------------------------------
// 单测
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn paragraphs(ast: &DocAst) -> Vec<String> {
        ast.blocks
            .iter()
            .filter_map(|block| match &block.kind {
                DocBlockKind::Paragraph { spans } => {
                    Some(spans.iter().map(|span| span.text.as_str()).collect())
                }
                _ => None,
            })
            .collect()
    }

    fn first_table(ast: &DocAst) -> &DocTable {
        ast.blocks
            .iter()
            .find_map(|block| match &block.kind {
                DocBlockKind::Table(table) => Some(table),
                _ => None,
            })
            .expect("table block")
    }

    #[test]
    fn parses_paragraphs_cjk_and_entities() {
        let ast = parse_html_document(
            "<p>你好，世界！ &amp; &#20013;&#25991;</p><p>第二段&nbsp;结束</p>",
        );
        assert_eq!(paragraphs(&ast), vec!["你好，世界！ & 中文", "第二段 结束"]);
        assert!(ast.warnings.is_empty());
    }

    #[test]
    fn malformed_html_is_tolerated() {
        let ast = parse_html_document("<p>第一段<p>第二段 <b>粗<b>体</div>");
        let texts = paragraphs(&ast);
        assert!(texts.iter().any(|text| text.contains("第一段")));
        assert!(texts.iter().any(|text| text.contains("第二段")));
        assert!(texts.iter().any(|text| text.contains("粗体")));
    }

    #[test]
    fn strips_style_script_comments_and_preheader() {
        let html = r#"
            <style>.hdr { font-weight: bold; }</style>
            <div style="display:none">隐藏 preheader 预览文本</div>
            <div style="visibility: hidden">也隐藏</div>
            <!-- 注释内容 -->
            <script>alert('x')</script>
            <p class="editor-class" style="color:#112233">正文<span style="font-weight:bold">加粗</span></p>
        "#;
        let ast = parse_html_document(html);
        assert_eq!(paragraphs(&ast), vec!["正文加粗"]);
        let DocBlockKind::Paragraph { spans } = &ast.blocks[0].kind else {
            panic!("paragraph");
        };
        assert_eq!(spans[0].color.as_deref(), Some("#112233"));
        assert!(spans[1].bold);
    }

    #[test]
    fn emphasis_color_and_links() {
        let ast = parse_html_document(
            r#"<p><a href="https://example.com/?a=1&amp;b=2">示例<i>链接</i></a>
               <a href="javascript:alert(1)">坏链接</a>
               <u style="background-color: #FFFF00">下划线</u></p>"#,
        );
        let texts = paragraphs(&ast);
        assert_eq!(texts[0].trim(), "示例链接 坏链接 下划线");
        assert_eq!(
            ast.links,
            vec![DocLink {
                text: "示例链接".to_string(),
                url: "https://example.com/?a=1&b=2".to_string()
            }]
        );
        let DocBlockKind::Paragraph { spans } = &ast.blocks[0].kind else {
            panic!("paragraph");
        };
        assert!(spans
            .iter()
            .any(|span| span.link.as_deref() == Some("https://example.com/?a=1&b=2")));
        assert!(spans.iter().any(|span| span.italic && span.link.is_some()));
        assert!(spans
            .iter()
            .any(|span| span.underline && span.background.as_deref() == Some("#ffff00")));
    }

    #[test]
    fn lists_ordered_unordered_and_nested() {
        let ast = parse_html_document(
            "<ul><li>甲</li><li>乙<ul><li>乙-1</li></ul></li></ul><ol><li>一</li><li>二</li></ol>",
        );
        let lists: Vec<(bool, Vec<String>)> = ast
            .blocks
            .iter()
            .filter_map(|block| match &block.kind {
                DocBlockKind::List { ordered, items } => Some((
                    *ordered,
                    items.iter().map(|item| item.plain_text()).collect(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            lists,
            vec![
                (false, vec!["甲".to_string(), "乙".to_string()]),
                (false, vec!["乙-1".to_string()]),
                (true, vec!["一".to_string(), "二".to_string()]),
            ]
        );
    }

    #[test]
    fn inline_images_with_cid() {
        let ast = parse_html_document(
            r#"<p>看图 <img src="cid:image001.png@01DABC" alt="示意"> 结束</p>"#,
        );
        assert_eq!(paragraphs(&ast), vec!["看图", "结束"]);
        assert_eq!(ast.images.len(), 1);
        let image = &ast.images[0];
        assert_eq!(image.content_id.as_deref(), Some("image001.png@01DABC"));
        assert_eq!(image.alt, "示意");
        assert_eq!(image.name.as_deref(), Some("image001.png"));
        assert!(ast
            .blocks
            .iter()
            .any(|block| matches!(&block.kind, DocBlockKind::Image(img) if img.content_id.as_deref() == Some("image001.png@01DABC"))));
    }

    #[test]
    fn table_merged_cells_and_zero_based_spans() {
        let html = r#"<table>
            <thead><tr><th>列 A</th><th>列 B</th><th>列 C</th></tr></thead>
            <tbody>
              <tr><td rowspan="2">合并行</td><td>B1</td><td>C1</td></tr>
              <tr><td colspan="2">跨列</td></tr>
              <tr><td>D1</td><td>D2</td><td>D3</td></tr>
            </tbody>
        </table>"#;
        let ast = parse_html_document(html);
        let table = first_table(&ast);
        assert_eq!(table.headers, vec!["列 A", "列 B", "列 C"]);
        assert_eq!(
            table.rows,
            vec![
                vec!["合并行", "B1", "C1"],
                vec!["合并行", "跨列", "跨列"],
                vec!["D1", "D2", "D3"],
            ]
        );
        assert_eq!(
            table.spans,
            vec![
                TableSpan {
                    row: 0,
                    col: 0,
                    rowspan: 2,
                    colspan: 1
                },
                TableSpan {
                    row: 1,
                    col: 1,
                    rowspan: 1,
                    colspan: 2
                },
            ]
        );
    }

    #[test]
    fn table_empty_cells_and_no_header() {
        let ast = parse_html_document(
            "<table><tr><td>a</td><td></td></tr><tr><td></td><td>b</td></tr></table>",
        );
        let table = first_table(&ast);
        assert!(table.headers.is_empty());
        assert_eq!(table.rows, vec![vec!["a", ""], vec!["", "b"]]);
        assert!(table.spans.is_empty());
    }

    #[test]
    fn table_class_style_header_is_ignored() {
        let html = r#"
            <style>.header-cell { font-weight: bold; background-color: #eee; }</style>
            <table>
              <tr><td class="header-cell">H1</td><td class="header-cell">H2</td></tr>
              <tr><td>V1</td><td>V2</td></tr>
            </table>
        "#;
        let ast = parse_html_document(html);
        let table = first_table(&ast);
        assert!(table.headers.is_empty());
        assert_eq!(table.rows, vec![vec!["H1", "H2"], vec!["V1", "V2"]]);
    }

    #[test]
    fn table_header_detection_variants() {
        // 首行全 <th>
        let th = parse_html_document(
            "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
        );
        assert_eq!(first_table(&th).headers, vec!["A", "B"]);
        assert_eq!(first_table(&th).rows, vec![vec!["1", "2"]]);

        // 首行全部 <b>/<strong> 包裹
        let bold = parse_html_document(
            "<table><tr><td><b>A</b></td><td><strong>B</strong></td></tr><tr><td>1</td><td>2</td></tr></table>",
        );
        assert_eq!(first_table(&bold).headers, vec!["A", "B"]);
        assert_eq!(first_table(&bold).rows, vec![vec!["1", "2"]]);

        // 首行全部行内 font-weight:bold
        let style_bold = parse_html_document(
            r#"<table><tr><td style="font-weight:700">A</td><td><span style="font-weight: bold">B</span></td></tr><tr><td>1</td><td>2</td></tr></table>"#,
        );
        assert_eq!(first_table(&style_bold).headers, vec!["A", "B"]);

        // 首行统一行内背景色
        let bg = parse_html_document(
            r#"<table><tr><td style="background-color:#F0F0F0">A</td><td style="background-color: #f0f0f0">B</td></tr><tr><td>1</td><td>2</td></tr></table>"#,
        );
        assert_eq!(first_table(&bg).headers, vec!["A", "B"]);

        // 混合（一个粗体一个普通）不算表头
        let mixed = parse_html_document(
            "<table><tr><td><b>A</b></td><td>B</td></tr><tr><td>1</td><td>2</td></tr></table>",
        );
        assert!(first_table(&mixed).headers.is_empty());
    }

    #[test]
    fn table_multi_row_thead_dedupes_consecutive_text() {
        let html = r#"<table>
            <thead>
              <tr><th>项目</th><th colspan="2">金额</th></tr>
              <tr><th>项目</th><th>本月</th><th>上月</th></tr>
            </thead>
            <tbody>
              <tr><td>房租</td><td>100</td><td>90</td></tr>
            </tbody>
        </table>"#;
        let ast = parse_html_document(html);
        let table = first_table(&ast);
        assert_eq!(table.headers, vec!["项目", "金额 / 本月", "金额 / 上月"]);
        assert_eq!(table.rows, vec![vec!["房租", "100", "90"]]);
        assert!(table.spans.is_empty());
    }

    #[test]
    fn thead_rowspan_header_merge_expands_into_headers_without_spans() {
        let html = r#"<table>
            <thead>
              <tr><th rowspan="2">名称</th><th colspan="2">数值</th></tr>
              <tr><th>低</th><th>高</th></tr>
            </thead>
            <tbody><tr><td>x</td><td>1</td><td>2</td></tr></tbody>
        </table>"#;
        let ast = parse_html_document(html);
        let table = first_table(&ast);
        assert_eq!(table.headers, vec!["名称", "数值 / 低", "数值 / 高"]);
        assert_eq!(table.rows, vec![vec!["x", "1", "2"]]);
        assert!(table.spans.is_empty());
    }

    #[test]
    fn table_large_span_is_clamped_with_warning() {
        let ast = parse_html_document(
            r#"<table><tr><td colspan="1000">宽</td></tr><tr><td rowspan="500">高</td><td>x</td></tr><tr><td>y</td><td>z</td></tr></table>"#,
        );
        let table = first_table(&ast);
        assert_eq!(table.rows.len(), 3);
        assert_eq!(table.rows[0].len(), MAX_SPAN);
        assert!(table
            .spans
            .iter()
            .any(|span| span.row == 0 && span.col == 0 && span.colspan == MAX_SPAN));
        // rowspan 被截断到剩余行数（3 - 1 = 2）。
        assert!(table
            .spans
            .iter()
            .any(|span| span.row == 1 && span.col == 0 && span.rowspan == 2));
        assert_eq!(table.rows[2][0], "高");
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("MAX_SPAN")));
    }

    #[test]
    fn table_span_boundary_and_invalid_values() {
        let html = r#"<table>
            <tr><th>h1</th><th>h2</th></tr>
            <tr><td rowspan="0" colspan="-2">A</td><td rowspan="99">B</td></tr>
            <tr><td>C</td><td>D</td></tr>
        </table>"#;
        let ast = parse_html_document(html);
        let table = first_table(&ast);
        // B 的 rowspan 在第二数据行占用 col 1，导致 D 右移到 col 2，网格为 3 列。
        assert_eq!(table.headers, vec!["h1", "h2", ""]);
        // rowspan=0/-2 按 1，colspan 非法按 1；rowspan=99 截断到表边界（2 行）。
        assert_eq!(table.rows[0], vec!["A", "B", ""]);
        assert_eq!(table.rows[1], vec!["C", "B", "D"]);
        let spans: Vec<TableSpan> = table
            .spans
            .iter()
            .copied()
            .filter(|span| span.col == 1)
            .collect();
        assert_eq!(
            spans,
            vec![TableSpan {
                row: 0,
                col: 1,
                rowspan: 2,
                colspan: 1
            }]
        );
        assert!(ast.warnings.iter().all(|w| !w.contains("非法")));
    }

    #[test]
    fn nested_table_is_flattened() {
        let html = r#"<table>
            <tr><td>外层</td><td>
                <table><tr><td>内1</td><td>内2</td></tr><tr><td>内3</td><td>内4</td></tr></table>
            </td></tr>
        </table>"#;
        let ast = parse_html_document(html);
        assert_eq!(ast.blocks.len(), 1);
        let table = first_table(&ast);
        assert_eq!(table.rows, vec![vec!["外层", "内1 内2 内3 内4"]]);
        assert!(ast.warnings.is_empty());
    }

    #[test]
    fn nested_table_depth_limit_flattens_and_warns() {
        // top=0, nested1=1, nested2=2, nested3=3, nested4=4 (> 3)
        let html = r#"<table><tr><td>L0
            <table><tr><td>L1
                <table><tr><td>L2
                    <table><tr><td>L3
                        <table><tr><td>L4</td></tr></table>
                    </td></tr></table>
                </td></tr></table>
            </td></tr></table>
        </td></tr></table>"#;
        let ast = parse_html_document(html);
        let table = first_table(&ast);
        let cell = &table.rows[0][0];
        assert!(cell.contains("L0"));
        assert!(cell.contains("L1"));
        assert!(cell.contains("L2"));
        assert!(cell.contains("L3"));
        assert!(cell.contains("L4"));
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("MAX_TABLE_NEST_DEPTH")));
    }

    #[test]
    fn nested_table_over_limit_falls_back_to_plain_text() {
        let mut inner_cells = String::new();
        for index in 0..=(MAX_TABLE_COLS + 5) {
            inner_cells.push_str(&format!("<td>{index}</td>"));
        }
        let html = format!(
            "<table><tr><td>外层</td><td><table><tr>{inner_cells}</tr></table></td></tr></table>"
        );
        let ast = parse_html_document(&html);
        let table = first_table(&ast);
        assert_eq!(table.rows.len(), 1);
        assert_eq!(table.rows[0][0], "外层");
        assert!(table.rows[0][1].contains("0"));
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("嵌套表格超过上限")));
    }

    #[test]
    fn table_row_limit_degrades_to_text_blocks() {
        let mut html = String::from("<table>");
        for index in 0..=MAX_TABLE_ROWS {
            html.push_str(&format!("<tr><td>行{index}</td><td>值{index}</td></tr>"));
        }
        html.push_str("</table>");
        let ast = parse_html_document(&html);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(block.kind, DocBlockKind::Table(_))));
        assert_eq!(ast.blocks.len(), MAX_TABLE_ROWS + 1);
        assert_eq!(ast.blocks[0].plain_text(), "行0 值0");
        assert!(ast.warnings.iter().any(|warning| warning.contains("行数")));
    }

    #[test]
    fn table_col_limit_degrades() {
        let mut html = String::from("<table><tr>");
        for index in 0..=MAX_TABLE_COLS {
            html.push_str(&format!("<td>{index}</td>"));
        }
        html.push_str("</tr></table>");
        let ast = parse_html_document(&html);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(block.kind, DocBlockKind::Table(_))));
        assert!(ast.warnings.iter().any(|warning| warning.contains("列数")));
    }

    #[test]
    fn table_cell_count_limit_degrades() {
        let rows = MAX_TABLE_CELLS / MAX_TABLE_COLS + 1; // 501 行 × 200 列 > 100_000
        let mut html = String::from("<table>");
        for _ in 0..rows {
            html.push_str(&format!(
                "<tr><td colspan=\"{}\">x</td></tr>",
                MAX_TABLE_COLS
            ));
        }
        html.push_str("</table>");
        let ast = parse_html_document(&html);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(block.kind, DocBlockKind::Table(_))));
        assert_eq!(ast.blocks.len(), rows);
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("单元格")));
    }

    #[test]
    fn code_block_from_pre() {
        let ast = parse_html_document(
            "<p>前</p><pre>fn main() {\n    println!(\"hi\");\n}</pre><p>后</p>",
        );
        let code = ast
            .blocks
            .iter()
            .find_map(|block| match &block.kind {
                DocBlockKind::Code { text } => Some(text.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(code, "fn main() {\n    println!(\"hi\");\n}");
        assert_eq!(paragraphs(&ast), vec!["前", "后"]);
    }

    #[test]
    fn quote_recognition_blockquote_containers_and_separator() {
        let blockquote = parse_html_document(
            "<p>新内容</p><blockquote><p>旧内容</p><blockquote><p>更旧</p></blockquote></blockquote>",
        );
        assert!(!blockquote.blocks[0].quoted);
        assert!(blockquote.blocks[1].quoted);
        assert_eq!(blockquote.blocks[1].quote_depth, 1);
        assert!(blockquote.blocks[2].quoted);
        assert_eq!(blockquote.blocks[2].quote_depth, 2);

        let gmail =
            parse_html_document(r#"<p>回复</p><div class="gmail_quote"><p>原邮件</p></div>"#);
        assert!(!gmail.blocks[0].quoted);
        assert!(gmail.blocks[1].quoted);

        let separator =
            parse_html_document("<p>最新回复</p><p>-----原始邮件-----</p><p>旧正文</p><p>更早</p>");
        assert!(!separator.blocks[0].quoted);
        assert!(separator.blocks[1].quoted);
        assert!(separator.blocks[2].quoted);
        assert!(separator.blocks[3].quoted);
    }

    #[test]
    fn english_separator_and_outlook_container() {
        let english = parse_html_document(
            "<div>reply</div><div>-------- Original Message --------</div><div>old</div>",
        );
        assert!(!english.blocks[0].quoted);
        assert!(english.blocks[1].quoted);
        assert!(english.blocks[2].quoted);

        let outlook = parse_html_document(r#"<div>new</div><div id="divRplyFwdMsg">From: x</div>"#);
        assert!(!outlook.blocks[0].quoted);
        assert!(outlook.blocks[1].quoted);
    }

    #[test]
    fn sanitize_text_removes_controls_and_escape_sequences() {
        assert_eq!(sanitize_text("a\u{0000}b\u{0007}c"), "abc");
        assert_eq!(sanitize_text("x\r\ny\rz\tw"), "x\ny\nz\tw");
        assert_eq!(sanitize_text("a\u{009b}31m\u{0085}b"), "ab");
        assert_eq!(
            sanitize_text("\u{001b}[31mred\u{001b}[0m \u{001b}]0;title\u{0007}ok"),
            "red ok"
        );
        // 8 位 C1 OSC introducer (U+009D) 与 C1 ST (U+009C) 终止符。
        assert_eq!(sanitize_text("a\u{009d}0;title\u{009c}b"), "ab");
        assert_eq!(sanitize_text("a\u{001b}]0;t\u{009c}b"), "ab");
        assert_eq!(sanitize_text("a\u{009b}31m\u{009d}x\u{009c}bc"), "abc");
        // DEL 与 C1 控制字符被去掉
        assert_eq!(sanitize_text("a\u{007f}b\u{0080}c"), "abc");
    }

    #[test]
    fn inline_style_truncates_long_multibyte_value_by_chars() {
        let long = "中".repeat(300);
        let declarations =
            parse_inline_style(&format!("color: {long}; font-family: {long}!important"));
        assert_eq!(declarations.len(), 2);
        assert_eq!(declarations[0].0, "color");
        assert_eq!(declarations[0].1.chars().count(), 128);
        assert!(declarations[0].1.chars().all(|ch| ch == '中'));
        assert_eq!(declarations[1].0, "font-family");
        assert_eq!(declarations[1].1.chars().count(), 128);
        assert!(!declarations[0].2);
        assert!(declarations[1].2);

        let ast = parse_html_document(&format!(r#"<p style="color: {long}">中文</p>"#));
        let DocBlockKind::Paragraph { spans } = &ast.blocks[0].kind else {
            panic!("paragraph");
        };
        assert_eq!(
            spans[0].color.as_deref().map(|color| color.chars().count()),
            Some(128)
        );
    }

    #[test]
    fn control_chars_in_html_are_sanitized() {
        let ast = parse_html_document("<p>前\u{001b}[31m红\u{0000}字</p>");
        assert_eq!(paragraphs(&ast), vec!["前红字"]);
    }

    #[test]
    fn plain_text_and_empty_html_fallback() {
        let empty = parse_html_document("");
        assert!(empty.blocks.is_empty());

        let plain = parse_html_document("just plain text");
        assert_eq!(paragraphs(&plain), vec!["just plain text"]);

        let text_ast = parse_plain_text("第一段\n第二行\n\n第二段");
        let texts = paragraphs(&text_ast);
        assert_eq!(texts, vec!["第一段\n第二行", "第二段"]);

        let fallback = parse_body(None, Some("纯文本正文"));
        assert_eq!(paragraphs(&fallback), vec!["纯文本正文"]);

        let body = parse_body(Some("<p>HTML</p>"), Some("plain"));
        assert_eq!(paragraphs(&body), vec!["HTML"]);

        // HTML 只有隐藏 preheader 时不回退显示它。
        let hidden_only = parse_html_document(r#"<div style="display:none">preheader</div>"#);
        assert!(hidden_only.blocks.is_empty());
    }

    #[test]
    fn preformatted_plain_text_keeps_lines_and_marks_quotes() {
        let ast = parse_plain_text("正文\n\n-----原始邮件-----\n旧内容");
        assert_eq!(ast.blocks.len(), 2);
        assert!(!ast.blocks[0].quoted);
        assert!(ast.blocks[1].quoted);
        assert_eq!(ast.blocks[1].plain_text(), "-----原始邮件-----\n旧内容");
    }

    #[test]
    fn quote_separator_splits_mixed_paragraph_and_plain_text() {
        let html = parse_html_document("<p>新回复<br>-----原始邮件-----<br>旧正文</p>");
        assert_eq!(html.blocks.len(), 2);
        assert!(!html.blocks[0].quoted);
        assert_eq!(html.blocks[0].plain_text(), "新回复");
        assert!(html.blocks[1].quoted);
        assert_eq!(html.blocks[1].plain_text(), "-----原始邮件-----\n旧正文");

        let plain = parse_plain_text("正文\n-----原始邮件-----\n旧内容");
        assert_eq!(plain.blocks.len(), 2);
        assert!(!plain.blocks[0].quoted);
        assert_eq!(plain.blocks[0].plain_text(), "正文");
        assert!(plain.blocks[1].quoted);
        assert_eq!(plain.blocks[1].plain_text(), "-----原始邮件-----\n旧内容");

        let styled = parse_html_document("<p><b>新</b><br>-----原始邮件-----<br>旧</p>");
        assert_eq!(styled.blocks.len(), 2);
        assert!(!styled.blocks[0].quoted);
        let DocBlockKind::Paragraph { spans } = &styled.blocks[0].kind else {
            panic!("paragraph");
        };
        assert_eq!(spans_plain_text(spans), "新");
        assert!(spans.iter().all(|span| span.bold));
        assert!(styled.blocks[1].quoted);
    }

    #[test]
    fn table_colspan_skips_rowspan_occupied_columns() {
        let html = r#"<table>
            <tr><td rowspan="2">A</td><td>B</td><td rowspan="2">C</td></tr>
            <tr><td colspan="2">D</td></tr>
        </table>"#;
        let ast = parse_html_document(html);
        let table = first_table(&ast);
        assert!(table.headers.is_empty());
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[0], vec!["A", "B", "C", "", ""]);
        assert_eq!(table.rows[1], vec!["A", "", "C", "D", "D"]);
        assert_eq!(table.rows[1][2], "C");
        assert_eq!(
            table.spans,
            vec![
                TableSpan {
                    row: 0,
                    col: 0,
                    rowspan: 2,
                    colspan: 1
                },
                TableSpan {
                    row: 0,
                    col: 2,
                    rowspan: 2,
                    colspan: 1
                },
                TableSpan {
                    row: 1,
                    col: 3,
                    rowspan: 1,
                    colspan: 2
                },
            ]
        );
    }

    #[test]
    fn table_span_huge_number_saturates_and_warns() {
        let huge = "99999999999999999999999999999999999999999999999999";
        let html =
            format!(r#"<table><tr><td colspan="{huge}">x</td></tr><tr><td>y</td></tr></table>"#);
        let ast = parse_html_document(&html);
        let table = first_table(&ast);
        assert_eq!(table.rows[0].len(), MAX_SPAN);
        assert_eq!(table.rows[0][0], "x");
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("MAX_SPAN")));

        let plus =
            parse_html_document(r#"<table><tr><td rowspan="+400">x</td><td>y</td></tr></table>"#);
        assert!(plus
            .warnings
            .iter()
            .any(|warning| warning.contains("MAX_SPAN")));
    }

    #[test]
    fn table_expanded_text_budget_degrades_large_merged_cell() {
        let cell_text = "a".repeat(1024);
        let mut html = String::from("<table>");
        html.push_str(&format!(
            r#"<tr><td rowspan="200" colspan="200">{cell_text}</td></tr>"#
        ));
        for _ in 1..200 {
            html.push_str("<tr></tr>");
        }
        html.push_str("</table>");
        let ast = parse_html_document(&html);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
        assert!(ast
            .blocks
            .iter()
            .any(|block| block.plain_text().contains("aaaa")));
    }

    #[test]
    fn nested_table_flatten_preserves_space_boundaries() {
        let normal = parse_html_document(
            "<table><tr><td>前<table><tr><td>内</td></tr></table>后</td></tr></table>",
        );
        assert_eq!(first_table(&normal).rows[0][0], "前 内 后");
        assert!(normal.warnings.is_empty());

        // 深度超限路径：顶层 0 → 1 → 2 → 3，第 3 层单元格内的表深度 4。
        let deep = parse_html_document(
            "<table><tr><td><table><tr><td><table><tr><td><table><tr><td>前<table><tr><td>深</td></tr></table>后</td></tr></table></td></tr></table></td></tr></table></td></tr></table>",
        );
        assert_eq!(first_table(&deep).rows[0][0], "前 深 后");
        assert!(deep
            .warnings
            .iter()
            .any(|warning| warning.contains("MAX_TABLE_NEST_DEPTH")));

        // 嵌套表自身超限路径。
        let mut inner_cells = String::new();
        for index in 0..=MAX_TABLE_COLS {
            inner_cells.push_str(&format!("<td>{index}</td>"));
        }
        let html =
            format!("<table><tr><td>前<table><tr>{inner_cells}</tr></table>后</td></tr></table>");
        let limited = parse_html_document(&html);
        let cell = &first_table(&limited).rows[0][0];
        assert!(cell.starts_with("前 "), "cell = {cell:?}");
        assert!(cell.ends_with(" 后"), "cell = {cell:?}");
        assert!(cell.contains(" 0 "));
        assert!(limited
            .warnings
            .iter()
            .any(|warning| warning.contains("嵌套表格超过上限")));
    }

    #[test]
    fn table_plain_text_includes_headers() {
        let ast = parse_html_document(
            "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>",
        );
        let block = ast
            .blocks
            .iter()
            .find(|block| matches!(&block.kind, DocBlockKind::Table(_)))
            .unwrap();
        assert_eq!(block.plain_text(), "A B\n1 2");
    }

    #[test]
    fn table_sibling_nested_tables_share_text_budget() {
        let first = "a".repeat(32);
        let second = "b".repeat(1000);
        let html = format!(
            "<table><tr><td>前<table><tr><td>{first}</td></tr></table>\
             <table><tr><td>{second}</td></tr></table>后</td></tr></table>"
        );
        // 第一个嵌套表可完成；第二个兄弟嵌套表累计超共享预算后应提前中止并降级。
        let (ast, _) = parse_html_document_with_table_budget(&html, 210);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
        let text: String = paragraphs(&ast).concat();
        assert!(text.contains("前"), "text = {text:?}");
        assert!(text.contains(&first), "text = {text:?}");
        assert!(!text.contains(&second), "text = {text:?}");
        assert!(!text.contains('b'), "text = {text:?}");
        assert!(text.len() <= 210, "len = {}", text.len());
    }

    #[test]
    fn table_outer_over_budget_degrade_path_stays_bounded() {
        let mut cells = String::new();
        for _ in 0..4 {
            cells.push_str("<span>aaaa</span>");
        }
        cells.push_str(&format!("TAIL{}", "x".repeat(100)));
        let html = format!("<table><tr><td>{cells}</td></tr></table>");
        let (ast, _) = parse_html_document_with_table_budget(&html, 50);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
        let text: String = paragraphs(&ast).concat();
        assert!(!text.is_empty());
        assert!(!text.contains("TAIL"), "text = {text:?}");
        assert!(text.len() <= 50, "len = {}", text.len());

        // 降级路径再次遇到超预算的嵌套表时同样提前中止，且不透支预算。
        let html = format!(
            "<table><tr><td>前<table><tr><td>{}</td></tr></table>后</td></tr></table>",
            "z".repeat(200)
        );
        let (nested, _) = parse_html_document_with_table_budget(&html, 64);
        assert!(nested
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert!(nested
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
        let nested_text: String = paragraphs(&nested).concat();
        assert!(!nested_text.contains('z'), "text = {nested_text:?}");
        assert!(nested_text.len() <= 64, "len = {}", nested_text.len());
    }

    #[test]
    fn sanitize_text_malformed_escape_sequences_keep_body() {
        // CSI 遇非 ASCII 中止但不吞掉后续正文。
        assert_eq!(sanitize_text("前\u{009b}中a后"), "前中a后");
        // 未结束的 CSI 不能被 ST (U+009C) 提前终止后吞掉正文。
        assert_eq!(sanitize_text("a\u{009b}31\u{009c}b"), "ab");
        // CSI 遇换行/ESC 中止，后续正文保留。
        assert_eq!(sanitize_text("a\u{009b}31\nb"), "a\nb");
        assert_eq!(sanitize_text("a\u{001b}[31\u{001b}[32mb"), "ab");
        // 中间字节后出现参数数字属非法字节：中止且不消费该数字。
        assert_eq!(sanitize_text("a\u{009b}31 32mb"), "a32mb");

        // OSC 遇换行中止，保留换行与后续正文。
        assert_eq!(sanitize_text("前\u{001b}]0;title\n正文"), "前\n正文");
        assert_eq!(sanitize_text("前\u{001b}]0;title\r\n正文"), "前\n正文");
        // 未终止的 OSC 超过长度上限后中止，尾部正文保留（BEL 仍按控制字符清理）。
        let payload = "x".repeat(MAX_OSC_PAYLOAD_CHARS + 100);
        let out = sanitize_text(&format!("a\u{001b}]{payload}\u{0007}TAIL"));
        assert_eq!(out, format!("a{}TAIL", "x".repeat(100)));
        // ESC 后非 `\` 时结束 OSC，不吞掉后续字符；后续若紧跟 CSI 仍应正常识别。
        assert_eq!(sanitize_text("a\u{001b}]0;x\u{001b}b"), "ab");
        assert_eq!(sanitize_text("a\u{001b}]0;x\u{001b}[31mb"), "ab");
        assert_eq!(sanitize_text("a\u{001b}]0;x\u{001b}\\b"), "ab");

        // MAX_CSI_CHARS 边界：恰好 256 个参数字节后仍可由终止字节正常结束；
        // 第 257 个参数字节触发超长中止，并保留剩余字符与正文。
        let csi_exact = format!("a\u{009b}{}mTAIL", "1".repeat(MAX_CSI_CHARS));
        assert_eq!(sanitize_text(&csi_exact), "aTAIL");
        let csi_over = format!("a\u{009b}{}mTAIL", "1".repeat(MAX_CSI_CHARS + 1));
        assert_eq!(sanitize_text(&csi_over), "a1mTAIL");
    }

    #[test]
    fn table_header_background_uses_last_declaration() {
        let transparent = parse_html_document(
            r#"<table><tr><td style="background-color:#eee;background-color:transparent">A</td></tr></table>"#,
        );
        let table = first_table(&transparent);
        assert!(table.headers.is_empty());
        assert_eq!(table.rows.len(), 1);
        assert_eq!(table.rows[0][0], "A");

        let invalid = parse_html_document(
            r#"<table><tr><td style="background-color:#eee;background-color:not-a-color">A</td></tr></table>"#,
        );
        assert!(first_table(&invalid).headers.is_empty());

        let alpha_zero = parse_html_document(
            r#"<table><tr><td style="background-color:#eee;background-color:rgba(0,0,0,0)">A</td></tr></table>"#,
        );
        assert!(first_table(&alpha_zero).headers.is_empty());

        for malformed in [
            "rgba(0,0,0,abc)",
            "rgb(foo)",
            "rgb(0 0 0 / 0%)",
            "#0000",
            "#00000000",
            "hsla(0, 100%, 50%, 0)",
        ] {
            let ast = parse_html_document(&format!(
                r#"<table><tr><td style="background-color:#eee;background-color:{malformed}">A</td></tr></table>"#
            ));
            assert!(
                first_table(&ast).headers.is_empty(),
                "malformed color should override to invalid: {malformed}"
            );
        }

        let empty = parse_html_document(
            r#"<table><tr><td style="background-color:#eee;background-color:">A</td></tr></table>"#,
        );
        assert!(first_table(&empty).headers.is_empty());

        let replaced = parse_html_document(
            r#"<table><tr><td style="background-color:#eee;background-color:#fafafa">A</td><td style="background-color:#fafafa;background-color:#eeeeee">B</td></tr></table>"#,
        );
        assert!(first_table(&replaced).headers.is_empty());

        let visible = parse_html_document(
            r#"<table><tr><td style="background-color:transparent;background-color:#F0F0F0">A</td><td style="background-color:#f0f0f0">B</td></tr></table>"#,
        );
        let table = first_table(&visible);
        assert_eq!(table.headers, vec!["A", "B"]);
        assert!(table.rows.is_empty());
    }

    #[test]
    fn visible_color_strict_validation() {
        for color in [
            "#000",
            "#fff",
            "#000f",
            "#ffff",
            "#000000",
            "#ffffff",
            "#000000ff",
            "#ffffffff",
            "red",
            "rgb(0,0,0)",
            "rgba(0,0,0,1)",
            "rgb(0 0 0)",
            "rgb(0 0 0 / 50%)",
            "rgba(0 0 0 / 0.5)",
            "hsl(0, 100%, 50%)",
            "hsla(0, 100%, 50%, 0.5)",
            "hsl(0 100% 50%)",
            "hsl(0deg 100% 50% / 50%)",
        ] {
            assert!(is_visible_color(color), "expected visible: {color}");
        }
        for color in [
            "",
            "transparent",
            "not-a-color",
            "#0000",
            "#fff0",
            "#00000000",
            "#ffffff00",
            "#12",
            "#12345",
            "#gggggg",
            "rgba(0,0,0,0)",
            "rgba(0, 0, 0, 0%)",
            "hsla(0, 100%, 50%, 0)",
            "rgb(0 0 0 / 0%)",
            "rgb(0 0 0 / 0)",
            "rgb(0,0,0 / 0)",
            "rgb(foo)",
            "rgba(0,0,0,abc)",
            "rgb(0,0)",
            "rgb(0,0,0,0)",
            "rgb(0 0 0 0)",
            "rgb(0 0 0 / )",
            "rgb(0 0 0 / 0 0)",
            "rgb(0,0,0))",
            "hsl(0, 100, 50%)",
            "hsl(0, 100%, 50%, 0)",
            "hsl(0 100% 50% / 0%)",
        ] {
            assert!(!is_visible_color(color), "expected invisible: {color}");
        }
    }

    #[test]
    fn hidden_style_uses_last_declaration_and_visibility_override() {
        let html = concat!(
            r#"<p style="display:none;display:block">可见</p>"#,
            r#"<p style="display:block;display:not-a-display">有效保留</p>"#,
            r#"<p style="display:block;display:none">隐藏</p>"#,
            r#"<div style="visibility:hidden">父隐<span style="visibility:visible">子显</span>后隐</div>"#,
            r#"<p style="visibility:hidden;visibility:visible">覆盖可见</p>"#,
            r#"<p style="visibility:visible;visibility:hidden">最终隐藏</p>"#,
            r#"<p style="display:none;display:not-a-display">最终仍隐藏</p>"#,
            r#"<p style="visibility:visible">前<span style="visibility:hidden">隐</span>后</p>"#,
        );
        let ast = parse_html_document(html);
        assert_eq!(
            paragraphs(&ast),
            vec!["可见", "有效保留", "子显", "覆盖可见", "前后"]
        );

        let only_hidden_visibility =
            parse_html_document(r#"<div style="visibility:hidden">隐藏正文</div>"#);
        assert!(only_hidden_visibility.blocks.is_empty());
    }

    #[test]
    fn table_text_budget_charges_copies_before_allocating() {
        let mut budget = TextBudget::new(4);
        assert_eq!(
            sanitize_text_bounded("abcde", &mut budget),
            Err(TableLimit::TextBytes)
        );
        assert_eq!(budget.used, 0);
        assert_eq!(
            sanitize_text_bounded("abcd", &mut budget),
            Ok("abcd".to_string())
        );
        assert_eq!(budget.used, 4);

        let mut budget = TextBudget::new(2);
        assert_eq!(
            collapse_whitespace_trim_bounded("abc", &mut budget),
            Err(TableLimit::TextBytes)
        );
        assert_eq!(budget.used, 0);
        let mut budget = TextBudget::new(3);
        assert_eq!(
            collapse_whitespace_trim_bounded(" a  b ", &mut budget),
            Ok("a b".to_string())
        );
        assert_eq!(budget.used, 3);

        let grid = vec![vec!["A".to_string()], vec!["B".to_string()]];
        let mut budget = TextBudget::new(4);
        assert_eq!(
            compute_headers(&grid, 2, &mut budget),
            Err(TableLimit::TextBytes)
        );
        assert_eq!(budget.used, 0);
        let mut budget = TextBudget::new(5);
        assert_eq!(
            compute_headers(&grid, 2, &mut budget),
            Ok(vec!["A / B".to_string()])
        );
        assert_eq!(budget.used, 5);

        // 表头拼接超预算时统一返回 TextBytes 并走降级。
        let header_ast =
            parse_html_document_with_table_budget("<table><tr><th>ABC</th></tr></table>", 12).0;
        assert!(header_ast
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert_eq!(paragraphs(&header_ast), vec!["ABC"]);
        assert!(header_ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));

        // 单节点超长文本在计费阶段即中止，不分配副本，也不触发整页回退。
        let huge = "x".repeat(10_000);
        let (huge_ast, _) = parse_html_document_with_table_budget(
            &format!("<table><tr><td>{huge}</td></tr></table>"),
            32,
        );
        assert!(huge_ast.blocks.is_empty());
        assert!(huge_ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
    }

    #[test]
    fn table_link_media_collection_is_budgeted() {
        let html =
            r#"<table><tr><td><a href="https://example.com/x">aaaaaaaaaa</a></td></tr></table>"#;
        let normal = parse_html_document(html);
        assert_eq!(normal.links.len(), 1);
        assert_eq!(normal.links[0].url, "https://example.com/x");
        assert_eq!(normal.links[0].text, "aaaaaaaaaa");

        let (limited, _) = parse_html_document_with_table_budget(html, 50);
        assert!(limited
            .blocks
            .iter()
            .any(|block| matches!(&block.kind, DocBlockKind::Table(_))));
        assert!(limited.links.is_empty());
        assert!(limited
            .warnings
            .iter()
            .any(|warning| warning.contains("链接文本")));

        // 降级路径同样受预算约束，不重复/无界收集链接文本。
        let degrade_html = format!(
            r#"<table><tr><td><a href="https://example.com/y">{}</a></td></tr></table>"#,
            "l".repeat(100)
        );
        let (degraded, _) = parse_html_document_with_table_budget(&degrade_html, 32);
        assert!(degraded
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert!(degraded.links.is_empty());
        assert!(degraded
            .warnings
            .iter()
            .any(|warning| warning.contains("链接文本")));
        let text: String = paragraphs(&degraded).concat();
        assert!(text.len() <= 32, "len = {}", text.len());
    }

    #[test]
    fn list_item_table_collects_links_and_images() {
        let html = r#"<ul><li>项<table><tr><td><a href="https://example.com/t">链接</a><img src="cid:pic.png@example.com" alt="图"></td></tr></table></li></ul>"#;
        let ast = parse_html_document(html);
        assert_eq!(ast.links.len(), 1);
        assert_eq!(ast.links[0].text, "链接");
        assert_eq!(ast.links[0].url, "https://example.com/t");
        assert_eq!(ast.images.len(), 1);
        assert_eq!(
            ast.images[0].content_id.as_deref(),
            Some("pic.png@example.com")
        );
        let list_text: String = ast.blocks.iter().map(DocBlock::plain_text).collect();
        assert!(list_text.contains("项"), "text = {list_text:?}");
        assert!(list_text.contains("链接"), "text = {list_text:?}");

        // 列表内表格的媒体收集同样受预算约束：链接文本超限时跳过并 warning，图片仍收集。
        let (limited, _) = parse_html_document_with_table_budget(html, 30);
        assert!(limited.links.is_empty());
        assert_eq!(limited.images.len(), 1);
        assert!(limited
            .warnings
            .iter()
            .any(|warning| warning.contains("链接文本")));
    }

    #[test]
    fn table_degrade_preserves_cell_text_between_two_and_three_times_budget() {
        let text = "x".repeat(100);
        let html = format!("<table><tr><td>{text}</td></tr></table>");
        // 正常提取约需 3N（sanitize + append + collapse）；2N < limit < 3N 时降级必须保留 N 字节文本。
        let (ast, suppressed) = parse_html_document_with_table_budget(&html, 250);
        assert!(suppressed);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert_eq!(paragraphs(&ast), vec![text]);
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
    }

    #[test]
    fn hidden_table_row_and_pre_child_do_not_revive_via_fallback() {
        let hidden_row = parse_html_document(
            r#"<table><tr style="display:none"><td>隐藏行文本</td></tr></table>"#,
        );
        assert!(hidden_row.blocks.is_empty());
        assert!(!hidden_row
            .warnings
            .iter()
            .any(|warning| warning.contains("回退")));

        let hidden_pre =
            parse_html_document(r#"<pre><span style="display:none">隐藏pre文本</span></pre>"#);
        assert!(hidden_pre.blocks.is_empty());
        assert!(!hidden_pre
            .warnings
            .iter()
            .any(|warning| warning.contains("回退")));

        let visible_pre =
            parse_html_document(r#"<pre>可见<span aria-hidden="true">隐藏</span>后文</pre>"#);
        assert_eq!(visible_pre.blocks.len(), 1);
        let text = visible_pre.blocks[0].plain_text();
        assert!(
            text.contains("可见") && text.contains("后文"),
            "text = {text:?}"
        );
        assert!(!text.contains("隐藏"), "text = {text:?}");
    }

    #[test]
    fn degraded_table_skips_hidden_cells() {
        let html = r#"<table><tr><td style="display:none">隐藏</td><th style="display:none">隐藏表头</th><td>可见</td></tr></table>"#;
        let (ast, suppressed) = parse_html_document_with_table_budget(html, 20);
        assert!(suppressed);
        assert!(ast
            .blocks
            .iter()
            .all(|block| !matches!(&block.kind, DocBlockKind::Table(_))));
        assert_eq!(paragraphs(&ast), vec!["可见"]);
        assert!(ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
    }

    #[test]
    fn list_item_table_enforces_structure_limits_and_budget() {
        let mut many_rows = String::from("<ul><li><table>");
        for _ in 0..=MAX_TABLE_ROWS {
            many_rows.push_str("<tr><td>x</td></tr>");
        }
        many_rows.push_str("</table></li></ul>");
        let row_ast = parse_html_document(&many_rows);
        assert!(row_ast
            .warnings
            .iter()
            .any(|warning| warning.contains("行数")));
        assert!(matches!(
            row_ast.blocks.first().map(|block| &block.kind),
            Some(DocBlockKind::List { .. })
        ));
        let row_text: String = row_ast.blocks.iter().map(DocBlock::plain_text).collect();
        assert_eq!(row_text.matches('x').count(), MAX_TABLE_ROWS + 1);

        let mut many_cols = String::from("<ul><li><table><tr>");
        for _ in 0..=MAX_TABLE_COLS {
            many_cols.push_str("<td>c</td>");
        }
        many_cols.push_str("</tr></table></li></ul>");
        let col_ast = parse_html_document(&many_cols);
        assert!(col_ast
            .warnings
            .iter()
            .any(|warning| warning.contains("列数")));
        let col_text: String = col_ast.blocks.iter().map(DocBlock::plain_text).collect();
        assert_eq!(col_text.matches('c').count(), MAX_TABLE_COLS + 1);

        let cell = "y".repeat(100);
        let html = format!("<ul><li><table><tr><td>{cell}</td></tr></table></li></ul>");
        let (budget_ast, suppressed) = parse_html_document_with_table_budget(&html, 250);
        assert!(suppressed);
        assert!(budget_ast
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
        assert!(!budget_ast
            .warnings
            .iter()
            .any(|warning| warning.contains("回退")));
        let text: String = budget_ast.blocks.iter().map(DocBlock::plain_text).collect();
        assert!(text.contains(&cell), "text = {text:?}");
    }

    #[test]
    fn parse_body_does_not_fallback_to_plain_text_when_suppressed() {
        let hidden = parse_body(
            Some(r#"<table><tr style="display:none"><td>隐藏</td></tr></table>"#),
            Some("纯文本兜底"),
        );
        assert!(hidden.blocks.is_empty());
        assert!(!hidden
            .warnings
            .iter()
            .any(|warning| warning.contains("回退")));

        let huge = "x".repeat(10_000);
        let html = format!("<table><tr><td>{huge}</td></tr></table>");
        let budget = parse_body_with_table_budget(Some(&html), Some("纯文本兜底"), 32);
        assert!(budget.blocks.is_empty());
        assert!(budget
            .warnings
            .iter()
            .any(|warning| warning.contains("展开文本")));
        assert!(!budget
            .warnings
            .iter()
            .any(|warning| warning.contains("回退")));

        let fallback = parse_body(Some("<p></p>"), Some("正常纯文本"));
        assert_eq!(fallback.blocks.len(), 1);
        assert_eq!(fallback.blocks[0].plain_text(), "正常纯文本");
    }

    #[test]
    fn collapse_whitespace_trim_in_place_and_bounded_capacity() {
        let input = "  甲\u{3000}\u{3000}乙  ";
        assert_eq!(collapse_whitespace_trim(input), "甲 乙");
        assert_eq!(
            collapse_whitespace_trim_in_place(input.to_string()),
            "甲 乙"
        );

        // 大量空白但折叠后仅 3 字节：预算只按折叠后长度计费，容量也按折叠后精确预留。
        let padded = format!("a{}b", " ".repeat(1000));
        let mut budget = TextBudget::new(3);
        let collapsed = collapse_whitespace_trim_bounded(&padded, &mut budget).unwrap();
        assert_eq!(collapsed, "a b");
        assert_eq!(collapsed.capacity(), 3);
        assert_eq!(budget.used, 3);
        let mut tight = TextBudget::new(2);
        assert_eq!(
            collapse_whitespace_trim_bounded(&padded, &mut tight),
            Err(TableLimit::TextBytes)
        );
        assert_eq!(tight.used, 0);
    }

    #[test]
    fn hidden_container_allows_visibility_visible_descendants() {
        let table = parse_html_document(
            r#"<div style="visibility:hidden">前<table><tr><td>隐<span style="visibility:visible">显</span>隐</td></tr></table>后</div>"#,
        );
        assert_eq!(first_table(&table).rows[0][0], "显");

        let pre = parse_html_document(
            r#"<pre style="visibility:hidden">隐<span style="visibility:visible">显</span>隐</pre>"#,
        );
        assert_eq!(pre.blocks.len(), 1);
        assert_eq!(pre.blocks[0].plain_text(), "显");

        let nested = parse_html_document(
            r#"<table><tr><td>前<table style="visibility:hidden"><tr><td>隐<span style="visibility:visible">显</span>隐</td></tr></table>后</td></tr></table>"#,
        );
        assert_eq!(first_table(&nested).rows[0][0], "前 显 后");

        let fully_hidden_table = parse_html_document(
            r#"<div style="visibility:hidden"><table><tr><td>全隐</td></tr></table></div>"#,
        );
        assert!(fully_hidden_table.blocks.is_empty());
        assert!(!fully_hidden_table
            .warnings
            .iter()
            .any(|warning| warning.contains("回退")));

        let fully_hidden_pre = parse_html_document(r#"<pre style="visibility:hidden">全隐</pre>"#);
        assert!(fully_hidden_pre.blocks.is_empty());
    }

    #[test]
    fn hidden_links_do_not_leak_urls_in_paragraph_or_list() {
        let paragraph = parse_html_document(
            r#"<p><a href="https://example.com/hidden" style="visibility:hidden">隐藏</a>可见</p>"#,
        );
        assert!(paragraph.links.is_empty());
        assert_eq!(paragraphs(&paragraph), vec!["可见"]);

        let display_none = parse_html_document(
            r#"<p>前<a href="https://example.com/none" style="display:none">隐</a>后</p>"#,
        );
        assert!(display_none.links.is_empty());
        assert_eq!(paragraphs(&display_none), vec!["前后"]);

        let list = parse_html_document(
            r#"<ul><li><a href="https://example.com/list-hidden" style="visibility:hidden">隐藏链接</a>可见项</li></ul>"#,
        );
        assert!(list.links.is_empty());
        let list_text: String = list.blocks.iter().map(DocBlock::plain_text).collect();
        assert!(list_text.contains("可见项"), "text = {list_text:?}");
        assert!(!list_text.contains("隐藏链接"), "text = {list_text:?}");

        let visible_override = parse_html_document(
            r#"<p><a href="https://example.com/visible" style="visibility:hidden"><span style="visibility:visible">显示</span></a></p>"#,
        );
        assert_eq!(visible_override.links.len(), 1);
        assert_eq!(visible_override.links[0].text, "显示");
    }

    #[test]
    fn inline_style_importance_overrides_normal_declarations() {
        let html = concat!(
            r#"<p style="display:none!important;display:block">隐藏1</p>"#,
            r#"<p style="display:none;display:block!important">可见1</p>"#,
            r#"<p style="display:none!important;display:block!important">可见2</p>"#,
            r#"<p style="visibility:hidden!important;visibility:visible">隐藏2</p>"#,
            r#"<p style="visibility:visible!important;visibility:hidden">可见3</p>"#,
            r#"<p style="mso-hide:all!important;mso-hide:none">隐藏3</p>"#,
            r#"<p style="mso-hide:none;mso-hide:all!important">隐藏4</p>"#,
            r#"<p style="mso-hide:all;mso-hide:none!important">可见4</p>"#,
        );
        let ast = parse_html_document(html);
        assert_eq!(paragraphs(&ast), vec!["可见1", "可见2", "可见3", "可见4"]);

        let important_bg = parse_html_document(
            r#"<table><tr><td style="background-color:#eee!important;background-color:transparent">A</td><td style="background-color:#eee">B</td></tr></table>"#,
        );
        assert_eq!(first_table(&important_bg).headers, vec!["A", "B"]);

        let important_clear = parse_html_document(
            r#"<table><tr><td style="background-color:#eee;background-color:transparent!important">A</td><td style="background-color:#eee">B</td></tr></table>"#,
        );
        assert!(first_table(&important_clear).headers.is_empty());

        let same_priority = parse_html_document(
            r#"<table><tr><td style="background-color:#eee!important;background-color:transparent!important">A</td><td style="background-color:#eee">B</td></tr></table>"#,
        );
        assert!(first_table(&same_priority).headers.is_empty());

        let styled = parse_html_document(concat!(
            r#"<p style="font-weight:bold!important;font-weight:normal;color:red!important;color:blue">强</p>"#,
            r#"<p style="font-weight:normal!important;font-weight:bold">弱</p>"#,
            r#"<p><span style="background-color:#eee!important;background-color:transparent">底</span></p>"#,
        ));
        let DocBlockKind::Paragraph { spans } = &styled.blocks[0].kind else {
            panic!("paragraph");
        };
        assert!(spans[0].bold);
        assert_eq!(spans[0].color.as_deref(), Some("red"));
        let DocBlockKind::Paragraph { spans } = &styled.blocks[1].kind else {
            panic!("paragraph");
        };
        assert!(!spans[0].bold);
        let DocBlockKind::Paragraph { spans } = &styled.blocks[2].kind else {
            panic!("paragraph");
        };
        assert_eq!(spans[0].background.as_deref(), Some("#eee"));
    }
}
