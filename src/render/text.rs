//! 默认 human 终端富文本视图（DESIGN.md §6.1.3 / P15d）。
//!
//! 输出顺序：邮件头 → 正文 → 附件/内嵌图片清单。所有动态文本先经共享
//! [`sanitize_inline`] / [`sanitize_multiline`] 净化控制字符与 ESC/CSI/OSC，
//! 再施加本渲染器自身的 ANSI 样式；`NO_COLOR` 只关闭自身 ANSI，不替代净化。

use std::io::IsTerminal;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::html_doc::{DocBlock, DocBlockKind, DocSpan, DocTable};
use crate::render::{sanitize_inline, sanitize_multiline, ReadBody, ReadContent};
use crate::smime::{SmimeKind, SmimeResult, SmimeStatus};

/// 非 TTY/未知终端宽度时使用的默认列数。
pub const DEFAULT_TERMINAL_WIDTH: usize = 100;
/// 表格列可压缩到的最小宽度。
const MIN_COLUMN_WIDTH: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextRenderOptions {
    /// 是否启用自身 ANSI 样式（`NO_COLOR` 存在时为 false）。
    pub color: bool,
    /// 终端可用列数（非 TTY/未知按 100）。
    pub width: usize,
}

impl TextRenderOptions {
    pub fn from_env() -> Self {
        let color = std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none();
        let width = if std::io::stdout().is_terminal() {
            terminal_size::terminal_size()
                .map(|(terminal_size::Width(width), _)| usize::from(width))
                .filter(|width| *width > 0)
                .unwrap_or(DEFAULT_TERMINAL_WIDTH)
        } else {
            DEFAULT_TERMINAL_WIDTH
        };
        Self { color, width }
    }

    #[allow(dead_code)]
    pub fn plain(width: usize) -> Self {
        Self {
            color: false,
            width,
        }
    }
}

/// 渲染终端富文本视图。
pub fn render_text(content: &ReadContent, options: &TextRenderOptions) -> String {
    let styler = Styler {
        enabled: options.color,
    };
    let width = options.width.max(20);
    let mut out = String::new();

    render_headers(&mut out, content, &styler);
    out.push('\n');

    let body = render_body(content, width, &styler);
    out.push_str(&body);
    if !out.ends_with('\n') {
        out.push('\n');
    }

    render_attachment_sections(&mut out, content, &styler);
    if !content.warnings.is_empty() {
        out.push('\n');
        out.push_str(&styler.style("1;33", "Warnings:"));
        out.push('\n');
        for warning in &content.warnings {
            out.push_str(&format!("  - {}\n", sanitize_inline(warning)));
        }
    }
    out
}

struct Styler {
    enabled: bool,
}

impl Styler {
    fn style(&self, code: &str, text: &str) -> String {
        if !self.enabled || text.is_empty() || code.is_empty() {
            return text.to_string();
        }
        format!("\x1b[{code}m{text}\x1b[0m")
    }

    fn header_label(&self, label: &str) -> String {
        self.style("1;7", label)
    }
}

fn render_headers(out: &mut String, content: &ReadContent, styler: &Styler) {
    let message = &content.message;
    let subject = message
        .subject
        .as_deref()
        .map(sanitize_inline)
        .filter(|subject| !subject.is_empty())
        .unwrap_or_else(|| "(no subject)".to_string());
    let from = message
        .from_addr
        .as_deref()
        .map(sanitize_inline)
        .filter(|from| !from.is_empty())
        .unwrap_or_else(|| "-".to_string());
    let to = join_addresses(&message.to_addrs);
    let cc = join_addresses(&message.cc_addrs);
    let date = format_date(message.received_at.as_deref());

    out.push_str(&format!(
        "{} {}\n",
        styler.header_label("Subject:"),
        subject
    ));
    out.push_str(&format!("{} {}\n", styler.header_label("From:"), from));
    out.push_str(&format!("{} {}\n", styler.header_label("To:"), to));
    out.push_str(&format!("{} {}\n", styler.header_label("Cc:"), cc));
    out.push_str(&format!("{} {}\n", styler.header_label("Date:"), date));

    if let Some(result) = &content.smime {
        out.push_str(&format!(
            "{} {}\n",
            styler.header_label("S/MIME:"),
            sanitize_inline(&format_smime_status(result))
        ));
    } else if let Some(raw) = content
        .message
        .smime
        .as_deref()
        .map(sanitize_inline)
        .filter(|raw| !raw.is_empty())
    {
        out.push_str(&format!("{} {}\n", styler.header_label("S/MIME:"), raw));
    }

    let mut attachment_parts = Vec::new();
    for entry in &content.attachments {
        let mut part = format!("{} ({})", entry.name, entry.display_size());
        if entry.inline {
            part.push_str(", inline");
        }
        attachment_parts.push(part);
    }
    let attachments_summary = if attachment_parts.is_empty() {
        "-".to_string()
    } else {
        format!(
            "{} ({})",
            content.attachments.len(),
            attachment_parts.join("; ")
        )
    };
    out.push_str(&format!(
        "{} {}\n",
        styler.header_label("Attachments:"),
        sanitize_inline(&attachments_summary)
    ));
}

fn join_addresses(addresses: &[String]) -> String {
    let joined = addresses
        .iter()
        .map(|address| sanitize_inline(address))
        .filter(|address| !address.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    if joined.is_empty() {
        "-".to_string()
    } else {
        joined
    }
}

fn format_date(raw: Option<&str>) -> String {
    let cleaned = raw.map(sanitize_inline).unwrap_or_default();
    if cleaned.is_empty() {
        return "-".to_string();
    }
    match chrono::DateTime::parse_from_rfc3339(&cleaned) {
        Ok(datetime) => datetime
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S %:z")
            .to_string(),
        Err(_) => cleaned,
    }
}

fn format_smime_status(result: &SmimeResult) -> String {
    let kind = match result.kind {
        SmimeKind::Encrypted => "encrypted",
        SmimeKind::Signed => "signed",
    };
    let status = match result.status {
        SmimeStatus::DecryptedAndVerified => "decrypted; signature valid",
        SmimeStatus::Decrypted => "decrypted",
        SmimeStatus::Verified => "signature valid",
        SmimeStatus::VerificationFailed => "signature verification failed",
        SmimeStatus::Unverified => "unverified",
    };
    let mut line = format!("{kind}; {status}");
    if let Some(signer) = &result.signer {
        if let Some(subject) = signer
            .subject
            .as_deref()
            .map(sanitize_inline)
            .filter(|subject| !subject.is_empty())
        {
            line.push_str(&format!("; signer: {subject}"));
        } else if let Some(email) = signer
            .email
            .as_deref()
            .map(sanitize_inline)
            .filter(|email| !email.is_empty())
        {
            line.push_str(&format!("; signer: {email}"));
        }
    }
    if let Some(warning) = result
        .warning
        .as_deref()
        .map(sanitize_inline)
        .filter(|warning| !warning.is_empty())
    {
        line.push_str(&format!("; warning: {warning}"));
    }
    line
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SegmentStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    code: bool,
    color: Option<String>,
    background: Option<String>,
    link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    text: String,
    style: SegmentStyle,
}

impl SegmentStyle {
    fn from_span(span: &DocSpan) -> Self {
        Self {
            bold: span.bold,
            italic: span.italic,
            underline: span.underline,
            strike: span.strike,
            code: span.code,
            color: span.color.clone(),
            background: span.background.clone(),
            link: span.link.clone(),
        }
    }

    fn ansi_prefix(&self, styler: &Styler) -> String {
        if !styler.enabled {
            return String::new();
        }
        let mut codes: Vec<String> = Vec::new();
        if self.bold {
            codes.push("1".to_string());
        }
        if self.italic {
            codes.push("3".to_string());
        }
        if self.underline || self.link.is_some() {
            codes.push("4".to_string());
        }
        if self.strike {
            codes.push("9".to_string());
        }
        if self.code {
            codes.push("36".to_string());
        }
        if self.link.is_some() && !self.code {
            codes.push("34".to_string());
        }
        if let Some(color) = self.color.as_deref().and_then(parse_css_color) {
            codes.push(format!("38;2;{};{};{}", color.0, color.1, color.2));
        }
        if let Some(color) = self.background.as_deref().and_then(parse_css_color) {
            codes.push(format!("48;2;{};{};{}", color.0, color.1, color.2));
        }
        if codes.is_empty() {
            String::new()
        } else {
            format!("\x1b[{}m", codes.join(";"))
        }
    }
}

fn parse_css_color(raw: &str) -> Option<(u8, u8, u8)> {
    let value = raw.trim().to_ascii_lowercase();
    if let Some(hex) = value.strip_prefix('#') {
        let chars: Vec<char> = hex.chars().collect();
        match chars.len() {
            3 => {
                let r = chars[0].to_digit(16)?;
                let g = chars[1].to_digit(16)?;
                let b = chars[2].to_digit(16)?;
                return Some(((r * 17) as u8, (g * 17) as u8, (b * 17) as u8));
            }
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                return Some((r, g, b));
            }
            _ => return None,
        }
    }
    match value.as_str() {
        "black" => Some((0, 0, 0)),
        "red" => Some((220, 50, 47)),
        "green" => Some((0, 160, 0)),
        "blue" => Some((38, 139, 210)),
        "yellow" => Some((181, 137, 0)),
        "magenta" | "purple" => Some((108, 113, 196)),
        "cyan" => Some((42, 161, 152)),
        "white" => Some((255, 255, 255)),
        "gray" | "grey" => Some((128, 128, 128)),
        "orange" => Some((203, 75, 22)),
        _ => None,
    }
}

fn spans_to_segments(spans: &[DocSpan]) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut link_text = String::new();
    let mut active_link: Option<String> = None;

    let flush_link =
        |segments: &mut Vec<Segment>, link_text: &mut String, active_link: &mut Option<String>| {
            if let Some(url) = active_link.take() {
                let url = sanitize_inline(&url);
                let suffix = if link_text.trim().is_empty() {
                    url
                } else if url.is_empty() {
                    String::new()
                } else {
                    format!(" ({url})")
                };
                if !suffix.is_empty() {
                    segments.push(Segment {
                        text: suffix,
                        style: SegmentStyle {
                            link: None,
                            underline: true,
                            ..SegmentStyle::default()
                        },
                    });
                }
            }
            link_text.clear();
        };

    for span in spans {
        let sanitized = sanitize_multiline(&span.text);
        let mut style = SegmentStyle::from_span(span);
        style.link = span.link.clone();
        if active_link.is_some() && active_link != span.link {
            flush_link(&mut segments, &mut link_text, &mut active_link);
        }
        if span.link.is_some() && active_link.is_none() {
            active_link = span.link.clone();
            link_text.clear();
        }
        if style.link.is_some() {
            link_text.push_str(&sanitized);
        }
        let pieces: Vec<&str> = sanitized.split('\n').collect();
        for (index, piece) in pieces.iter().enumerate() {
            if index > 0 {
                segments.push(Segment {
                    text: "\n".to_string(),
                    style: SegmentStyle::default(),
                });
            }
            if !piece.is_empty() {
                push_segment(&mut segments, piece.to_string(), style.clone());
            }
        }
    }
    flush_link(&mut segments, &mut link_text, &mut active_link);
    segments
}

fn push_segment(segments: &mut Vec<Segment>, text: String, style: SegmentStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = segments.last_mut() {
        if last.style == style && last.text != "\n" {
            last.text.push_str(&text);
            return;
        }
    }
    segments.push(Segment { text, style });
}

fn split_segments_lines(segments: &[Segment]) -> Vec<Vec<Segment>> {
    let mut lines: Vec<Vec<Segment>> = vec![Vec::new()];
    for segment in segments {
        let mut first = true;
        for part in segment.text.split('\n') {
            if !first {
                lines.push(Vec::new());
            }
            first = false;
            if !part.is_empty() {
                if let Some(line) = lines.last_mut() {
                    let piece = Segment {
                        text: part.to_string(),
                        style: segment.style.clone(),
                    };
                    if let Some(last) = line.last_mut() {
                        if last.style == piece.style {
                            last.text.push_str(&piece.text);
                            continue;
                        }
                    }
                    line.push(piece);
                }
            }
        }
    }
    lines
}

fn wrap_segments(segments: &[Segment], max_width: usize) -> Vec<Vec<Segment>> {
    let max_width = max_width.max(1);
    let logical_lines = split_segments_lines(segments);
    let mut result: Vec<Vec<Segment>> = Vec::new();
    for logical in logical_lines {
        let mut current: Vec<Segment> = Vec::new();
        let mut current_width = 0usize;
        let mut has_content = false;
        for segment in &logical {
            for ch in segment.text.chars() {
                let ch = if ch == '\t' { ' ' } else { ch };
                let width = if ch == '\t' {
                    4
                } else {
                    UnicodeWidthChar::width(ch).unwrap_or(0)
                };
                if width == 0 && !ch.is_control() {
                    push_segment(&mut current, ch.to_string(), segment.style.clone());
                    continue;
                }
                if current_width + width > max_width && current_width > 0 {
                    result.push(std::mem::take(&mut current));
                    current_width = 0;
                    has_content = false;
                    if ch == ' ' {
                        continue;
                    }
                }
                let mut text = String::new();
                text.push(ch);
                if ch == '\t' {
                    text = "    ".to_string();
                    current_width += 4;
                } else {
                    current_width += width;
                }
                has_content = true;
                push_segment(&mut current, text, segment.style.clone());
            }
        }
        let _ = has_content;
        result.push(current);
    }
    if result.is_empty() {
        result.push(Vec::new());
    }
    result
}

fn render_segments_line(line: &[Segment], styler: &Styler) -> String {
    let mut out = String::new();
    for segment in line {
        let prefix = segment.style.ansi_prefix(styler);
        let text = sanitize_multiline(&segment.text);
        if prefix.is_empty() {
            out.push_str(&text);
        } else {
            out.push_str(&prefix);
            out.push_str(&text);
            out.push_str("\x1b[0m");
        }
    }
    out
}

fn render_wrapped_segments(
    segments: &[Segment],
    first_prefix: &str,
    continuation_prefix: &str,
    width: usize,
    styler: &Styler,
) -> Vec<String> {
    let first_width = UnicodeWidthStr::width(first_prefix);
    let cont_width = UnicodeWidthStr::width(continuation_prefix);
    let avail = width.saturating_sub(first_width.max(cont_width)).max(10);
    let wrapped = wrap_segments(segments, avail);
    let mut lines = Vec::new();
    for (index, line) in wrapped.iter().enumerate() {
        let prefix = if index == 0 {
            first_prefix
        } else {
            continuation_prefix
        };
        lines.push(format!("{prefix}{}", render_segments_line(line, styler)));
    }
    lines
}

fn render_body(content: &ReadContent, width: usize, styler: &Styler) -> String {
    if matches!(content.body, ReadBody::Empty) {
        return "(empty body)\n".to_string();
    }
    if content.ast.blocks.is_empty() {
        // 解析结果为空时至少显示纯文本/HTML 转文本兜底。
        let fallback = match &content.body {
            ReadBody::Html(html) => crate::html_text::html_to_text(html),
            ReadBody::Text(text) => text.clone(),
            ReadBody::Empty => String::new(),
        };
        if fallback.trim().is_empty() {
            return "(empty body)\n".to_string();
        }
        let segments = vec![Segment {
            text: sanitize_multiline(&fallback),
            style: SegmentStyle::default(),
        }];
        return render_wrapped_segments(&segments, "", "", width, styler).join("\n") + "\n";
    }

    let mut out = String::new();
    let mut previous_quoted = false;
    let mut first_block = true;
    for block in &content.ast.blocks {
        let quoted = block.quoted || block.quote_depth > 0;
        let depth = if quoted {
            usize::from(block.quote_depth.max(1))
        } else {
            0
        };
        if quoted && !previous_quoted && !first_block {
            out.push('\n');
            out.push_str(&styler.style("2", "──────────────── 引用历史 ────────────────"));
            out.push('\n');
            out.push('\n');
        }
        if !first_block && !(quoted && !previous_quoted) {
            out.push('\n');
        }
        first_block = false;
        previous_quoted = quoted;

        let indent = if quoted {
            format!("{}│ ", "  ".repeat(depth.saturating_sub(1)))
        } else {
            String::new()
        };
        let indent_width = UnicodeWidthStr::width(indent.as_str());
        let block_lines = render_block(
            block,
            content,
            width.saturating_sub(indent_width).max(10),
            styler,
        );
        for line in block_lines {
            if line.is_empty() {
                out.push('\n');
            } else {
                out.push_str(&indent);
                out.push_str(&line);
                out.push('\n');
            }
        }
    }
    out
}

fn render_block(
    block: &DocBlock,
    content: &ReadContent,
    width: usize,
    styler: &Styler,
) -> Vec<String> {
    match &block.kind {
        DocBlockKind::Paragraph { spans } => {
            let segments = spans_to_segments(spans);
            render_wrapped_segments(&segments, "", "", width, styler)
        }
        DocBlockKind::List { ordered, items } => {
            let mut lines = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let marker = if *ordered {
                    format!("{}. ", index + 1)
                } else {
                    "• ".to_string()
                };
                let continuation = " ".repeat(UnicodeWidthStr::width(marker.as_str()));
                let segments = spans_to_segments(&item.spans);
                lines.extend(render_wrapped_segments(
                    &segments,
                    &marker,
                    &continuation,
                    width,
                    styler,
                ));
            }
            lines
        }
        DocBlockKind::Table(table) => render_table(table, width, styler),
        DocBlockKind::Image(image) => {
            let name = content.image_display_name(image);
            vec![styler.style("2", &format!("[内嵌图片: {name}]"))]
        }
        DocBlockKind::Code { text } => {
            let cleaned = sanitize_multiline(text);
            let mut lines = Vec::new();
            for raw_line in cleaned.split('\n') {
                let expanded = raw_line.replace('\t', "    ");
                if expanded.is_empty() {
                    lines.push(String::new());
                    continue;
                }
                let segments = vec![Segment {
                    text: expanded,
                    style: SegmentStyle {
                        code: true,
                        ..SegmentStyle::default()
                    },
                }];
                lines.extend(render_wrapped_segments(&segments, "", "  ", width, styler));
            }
            if lines.is_empty() {
                lines.push(String::new());
            }
            lines
        }
    }
}

fn render_table(table: &DocTable, width: usize, styler: &Styler) -> Vec<String> {
    let columns = table
        .headers
        .len()
        .max(table.rows.iter().map(Vec::len).max().unwrap_or(0));
    if columns == 0 {
        return Vec::new();
    }
    let headers: Vec<String> = (0..columns)
        .map(|index| {
            table
                .headers
                .get(index)
                .map(|cell| sanitize_table_cell(cell))
                .unwrap_or_default()
        })
        .collect();
    let rows: Vec<Vec<String>> = table
        .rows
        .iter()
        .map(|row| {
            (0..columns)
                .map(|index| {
                    row.get(index)
                        .map(|cell| sanitize_table_cell(cell))
                        .unwrap_or_default()
                })
                .collect()
        })
        .collect();

    let gaps = 3 * columns.saturating_sub(1);
    let available = width.max(10);
    let mut widths: Vec<usize> = (0..columns)
        .map(|col| {
            let header_width = UnicodeWidthStr::width(headers[col].as_str());
            let row_width = rows
                .iter()
                .map(|row| UnicodeWidthStr::width(row[col].as_str()))
                .max()
                .unwrap_or(0);
            header_width.max(row_width)
        })
        .collect();

    let total: usize = widths.iter().sum::<usize>() + gaps;
    let has_header = table.headers.iter().any(|cell| !cell.trim().is_empty());

    if total <= available {
        return render_table_grid(&headers, &rows, &widths, has_header, styler);
    }

    // 先尝试压缩列宽/换行。
    let budget = available.saturating_sub(gaps);
    if budget >= columns * MIN_COLUMN_WIDTH {
        // 按比例压缩超宽列，最小 MIN_COLUMN_WIDTH。
        let sum_widths: usize = widths.iter().sum();
        if sum_widths > budget {
            let mut remaining = budget;
            let mut order: Vec<usize> = (0..columns).collect();
            order.sort_by(|a, b| widths[*b].cmp(&widths[*a]));
            let mut widths_new = vec![0usize; columns];
            let mut unassigned = columns;
            for (position, &col) in order.iter().enumerate() {
                let min_remaining = (unassigned - 1) * MIN_COLUMN_WIDTH;
                let proportional = if unassigned > 0 {
                    (widths[col] * budget) / sum_widths.max(1)
                } else {
                    widths[col]
                };
                let cap = remaining.saturating_sub(min_remaining);
                let allocated = widths[col]
                    .min(proportional.max(MIN_COLUMN_WIDTH))
                    .min(cap.max(MIN_COLUMN_WIDTH))
                    .min(remaining);
                widths_new[col] = allocated.max(1);
                remaining = remaining.saturating_sub(widths_new[col]);
                unassigned -= 1;
                let _ = position;
            }
            if widths_new.iter().sum::<usize>() <= budget
                && widths_new.iter().all(|width| *width >= MIN_COLUMN_WIDTH)
            {
                widths = widths_new;
                return render_table_grid(&headers, &rows, &widths, has_header, styler);
            }
        }
    }

    // 仍超宽：降级为逐行卡片。
    render_table_cards(&headers, &rows, has_header, styler)
}

fn sanitize_table_cell(cell: &str) -> String {
    let cleaned = sanitize_multiline(cell);
    let mut out = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        if ch == '\n' || ch == '\t' || ch == '\r' {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_string()
}

fn render_table_grid(
    headers: &[String],
    rows: &[Vec<String>],
    widths: &[usize],
    has_header: bool,
    styler: &Styler,
) -> Vec<String> {
    let mut lines = Vec::new();
    if has_header {
        let header_lines = render_grid_row(headers, widths);
        for line in header_lines {
            lines.push(styler.style("1", &line));
        }
        let separator = widths
            .iter()
            .map(|width| "-".repeat(*width))
            .collect::<Vec<_>>()
            .join("-+-");
        lines.push(styler.style("2", &separator));
    }
    for row in rows {
        lines.extend(render_grid_row(row, widths));
    }
    lines
}

fn render_grid_row(cells: &[String], widths: &[usize]) -> Vec<String> {
    let wrapped: Vec<Vec<String>> = cells
        .iter()
        .enumerate()
        .map(|(index, cell)| wrap_cell(cell, widths.get(index).copied().unwrap_or(1).max(1)))
        .collect();
    let row_height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let mut lines = Vec::new();
    for line_index in 0..row_height {
        let mut parts = Vec::new();
        for (col, width) in widths.iter().enumerate() {
            let cell_line = wrapped
                .get(col)
                .and_then(|lines| lines.get(line_index))
                .map(String::as_str)
                .unwrap_or("");
            let padding = width.saturating_sub(UnicodeWidthStr::width(cell_line));
            parts.push(format!("{cell_line}{}", " ".repeat(padding)));
        }
        lines.push(parts.join(" | ").trim_end().to_string());
    }
    lines
}

fn wrap_cell(text: &str, width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if current_width + w > width && current_width > 0 {
            lines.push(current.trim_end().to_string());
            current.clear();
            current_width = 0;
            if ch == ' ' {
                continue;
            }
        }
        current.push(ch);
        current_width += w;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current.trim_end().to_string());
    }
    lines
}

fn render_table_cards(
    headers: &[String],
    rows: &[Vec<String>],
    has_header: bool,
    styler: &Styler,
) -> Vec<String> {
    let columns = headers.len();
    let names: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(index, header)| {
            if header.trim().is_empty() {
                format!("列{}", index + 1)
            } else {
                header.clone()
            }
        })
        .collect();
    let mut lines = Vec::new();
    if has_header && rows.is_empty() {
        // 只有表头也输出一行卡片，避免信息丢失。
        lines.push(format!(
            "行 1: {}",
            names
                .iter()
                .map(|name| format!("{name}="))
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    for (row_index, row) in rows.iter().enumerate() {
        let mut parts = Vec::new();
        for (col, name) in names.iter().enumerate().take(columns) {
            let value = row.get(col).map(String::as_str).unwrap_or("");
            parts.push(format!("{name}={value}"));
        }
        lines.push(format!("行 {}: {}", row_index + 1, parts.join("; ")));
    }
    if lines.is_empty() {
        return Vec::new();
    }
    lines.push(styler.style(
        "2",
        "提示: 表格过宽已降级为逐行卡片，可用 `eas-cli read --open` 查看原版排版",
    ));
    lines
}

fn render_attachment_sections(out: &mut String, content: &ReadContent, styler: &Styler) {
    if content.attachments.is_empty() {
        return;
    }
    out.push('\n');
    out.push_str(&styler.style("1", "Attachments:"));
    out.push('\n');
    for entry in &content.attachments {
        let mut tags = Vec::new();
        if entry.inline {
            tags.push("inline".to_string());
        }
        if entry.source == crate::render::AttachmentSource::SmimeInner {
            tags.push("S/MIME inner".to_string());
        }
        let tag_text = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        out.push_str(&format!(
            "  - {} ({}){}\n",
            sanitize_inline(&entry.name),
            entry.display_size(),
            tag_text
        ));
    }
    if !content.inline_images.is_empty() {
        out.push('\n');
        out.push_str(&styler.style("1", "Inline images:"));
        out.push('\n');
        for entry in &content.inline_images {
            out.push_str(&format!(
                "  - [内嵌图片: {}]\n",
                sanitize_inline(&entry.name)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::test_support::{content_with_html, stored_message};
    use crate::smime::{SignerInfo, SmimeBackend, SmimeKind, SmimeResult, SmimeStatus};
    use crate::store::StoredAttachment;
    use unicode_width::UnicodeWidthStr;

    fn attachment(
        id: i64,
        name: &str,
        size: u32,
        inline: bool,
        cid: Option<&str>,
    ) -> StoredAttachment {
        StoredAttachment {
            id,
            display_name: Some(name.to_string()),
            file_reference: format!("ref-{id}"),
            size: Some(size),
            is_inline: inline,
            content_id: cid.map(str::to_string),
            local_path: None,
        }
    }

    #[test]
    fn renders_headers_body_and_attachment_sections_in_order() {
        let mut message = stored_message();
        message.subject = Some("Hi".to_string());
        message.from_addr = Some("Alice <alice@example.com>".to_string());
        message.to_addrs = vec!["Bob <bob@example.com>".to_string()];
        message.cc_addrs = vec!["Carol <carol@example.com>".to_string()];
        message.received_at = None;
        message.attachments = vec![attachment(5, "报告.pdf", 2048, false, None)];
        let mut content = content_with_html(Some("<p>Hello</p><p>World</p>"), None, message);
        content.warnings.clear();
        let out = render_text(&content, &TextRenderOptions::plain(100));

        let subject_pos = out.find("Subject: Hi").unwrap();
        let from_pos = out.find("From: Alice <alice@example.com>").unwrap();
        let to_pos = out.find("To: Bob <bob@example.com>").unwrap();
        let cc_pos = out.find("Cc: Carol <carol@example.com>").unwrap();
        let date_pos = out.find("Date: -").unwrap();
        let att_pos = out.find("Attachments: 1 (报告.pdf (2.0 KiB))").unwrap();
        let body_pos = out.find("Hello").unwrap();
        let section_pos = out.rfind("Attachments:\n").unwrap();
        assert!(subject_pos < from_pos && from_pos < to_pos && to_pos < cc_pos);
        assert!(cc_pos < date_pos && date_pos < att_pos && att_pos < body_pos);
        assert!(body_pos < section_pos);
        assert!(out.contains("Hello\n\nWorld\n"));
        assert!(out.contains("  - 报告.pdf (2.0 KiB)\n"));
    }

    #[test]
    fn color_adds_ansi_and_plain_has_none() {
        let content = content_with_html(Some("<p><b>粗体</b> 文本</p>"), None, stored_message());
        let plain = render_text(&content, &TextRenderOptions::plain(100));
        assert!(!plain.contains('\x1b'));
        let colored = render_text(
            &content,
            &TextRenderOptions {
                color: true,
                width: 100,
            },
        );
        assert!(colored.contains("\x1b["));
        assert!(colored.contains("\x1b[1;7mSubject:\x1b[0m"));
        assert!(colored.contains("粗体"));
    }

    #[test]
    fn renders_links_lists_quotes_and_inline_image_placeholder() {
        let mut message = stored_message();
        message.attachments = vec![attachment(9, "图片.png", 123, true, Some("cid1@x"))];
        let mut content = content_with_html(
            Some(
                r#"<p>看 <a href="https://example.com/a">链接</a> 和 <b>粗体</b></p>
                <ul><li>项1</li><li>项2</li></ul>
                <blockquote><p>旧内容</p></blockquote>
                <p><img src="cid:cid1@x" alt="示意"></p>"#,
            ),
            None,
            message,
        );
        content.warnings.clear();
        let out = render_text(&content, &TextRenderOptions::plain(100));
        assert!(out.contains("链接 (https://example.com/a)"));
        assert!(out.contains("粗体"));
        assert!(out.contains("• 项1"));
        assert!(out.contains("• 项2"));
        assert!(out.contains("引用历史"));
        assert!(out.contains("│ 旧内容"));
        assert!(out.contains("[内嵌图片: 图片.png]"));
        assert!(out.contains("Attachments:\n"));
        assert!(out.contains("  - 图片.png (123 B) [inline]\n"));
        assert!(out.contains("Inline images:\n  - [内嵌图片: 图片.png]\n"));
    }

    #[test]
    fn table_grid_uses_unicode_width_alignment() {
        let html = r#"<table><thead><tr><th>列 A</th><th>列 B</th></tr></thead>
            <tbody><tr><td>中文</td><td>值</td></tr></tbody></table>"#;
        let mut content = content_with_html(Some(html), None, stored_message());
        content.warnings.clear();
        let out = render_text(&content, &TextRenderOptions::plain(40));
        assert!(out.contains("列 A | 列 B"), "out={out}");
        assert!(out.contains("中文 | 值"), "out={out}");
        assert!(!out.contains("行 1:"));
        for line in out.lines() {
            assert!(
                UnicodeWidthStr::width(line) <= 40,
                "line too wide: {line:?} width={}",
                UnicodeWidthStr::width(line)
            );
        }
    }

    #[test]
    fn narrow_table_degrades_to_cards_with_open_hint() {
        let html = r#"<table><tr><th>Column A</th><th>Column B</th><th>Column C</th><th>Column D</th><th>Column E</th></tr>
            <tr><td>1</td><td>2</td><td>3</td><td>4</td><td>5</td></tr></table>"#;
        let mut content = content_with_html(Some(html), None, stored_message());
        content.warnings.clear();
        let out = render_text(&content, &TextRenderOptions::plain(20));
        assert!(
            out.contains("行 1: Column A=1; Column B=2; Column C=3; Column D=4; Column E=5"),
            "out={out}"
        );
        assert!(out.contains("eas-cli read --open"), "out={out}");
    }

    #[test]
    fn sanitizes_control_and_ansi_injections_in_all_dynamic_fields() {
        let mut message = stored_message();
        message.subject = Some("\x1b]0;TITLE\x07主题\x1b[31m\u{9b}2J".to_string());
        message.from_addr = Some("Evil\x1b[2J <evil@example.com>".to_string());
        message.attachments = vec![attachment(1, "evil\x1b[31m.pdf", 10, false, None)];
        let html = "<p>body\x1b]0;X\x07 text</p><p><a href=\"https://example.com/a\x1b[31m\">link\x1b[2J</a></p>";
        let mut content = content_with_html(Some(html), None, message);
        content.warnings.clear();
        content.warnings.push("\x1b[31mWARN\x1b[0m".to_string());
        let out = render_text(&content, &TextRenderOptions::plain(100));
        assert!(!out.contains('\x1b'), "escape leaked: {out:?}");
        assert!(!out.contains('\x07'), "BEL leaked: {out:?}");
        assert!(!out.contains('\u{9b}'), "C1 CSI leaked: {out:?}");
        assert!(out.contains("主题"));
        assert!(out.contains("body text"));
        assert!(out.contains("WARN"));
        assert!(out.contains("evil.pdf"));
        assert!(out.contains("https://example.com/a"));
    }

    #[test]
    fn renders_smime_status_signer_and_warnings() {
        let mut content = content_with_html(Some("<p>inner</p>"), None, stored_message());
        content.smime = Some(SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::DecryptedAndVerified,
            backend: Some(SmimeBackend::OpensslPfx),
            signer: Some(SignerInfo {
                subject: Some("CN=Example".to_string()),
                issuer: Some("CN=CA".to_string()),
                email: Some("sender@example.com".to_string()),
            }),
            body_text: None,
            warning: Some("inner warning".to_string()),
            error: None,
            body_authoritative: true,
            inner: None,
        });
        content.warnings = vec!["inner warning".to_string()];
        let out = render_text(&content, &TextRenderOptions::plain(100));
        assert!(out.contains("S/MIME: encrypted; decrypted; signature valid; signer: CN=Example"));
        assert!(out.contains("Warnings:\n  - inner warning\n"));
    }

    #[test]
    fn plain_text_email_uses_text_path_and_warns_no_html() {
        let mut message = stored_message();
        message.body_text = Some("第一段\n\n第二段".to_string());
        let content = content_with_html(None, Some("第一段\n\n第二段"), message);
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("no HTML body")));
        let out = render_text(&content, &TextRenderOptions::plain(100));
        assert!(out.contains("第一段"));
        assert!(out.contains("第二段"));
        assert!(out.contains("Warnings:"));
    }
}
