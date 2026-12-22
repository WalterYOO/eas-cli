//! 极简 HTML → 可读文本转换（纯函数、无第三方依赖）。
//!
//! 目标是把邮件 HTML 正文转成适合终端阅读的纯文本：
//! - 去掉注释、`<script>` / `<style>` / `<head>` 内容；
//! - 块级标签转为换行/段落，列表项前加 `- `，`<br>` 转为换行；
//! - 保留 `<a href>` 的文本并附加 URL（跳过 `javascript:` 等不安全 scheme）；
//! - 解码常见命名实体与十进制/十六进制数字实体；
//! - 折叠标签间/行内连续空白，保留中文等非 ASCII 字符。
//!
//! 实现面向健壮性：任意 malformed 输入都不 panic。

/// 把 HTML 转成可读纯文本。
pub fn html_to_text(html: &str) -> String {
    let chars: Vec<char> = html.chars().collect();
    let mut out = String::new();
    let mut anchors: Vec<(Option<String>, usize)> = Vec::new();
    let mut i = 0;
    let len = chars.len();

    while i < len {
        let ch = chars[i];
        if ch != '<' {
            let start = i;
            while i < len && chars[i] != '<' {
                i += 1;
            }
            let raw: String = chars[start..i].iter().collect();
            let decoded = decode_entities(&raw);
            push_text(&mut out, &decoded);
            continue;
        }

        // 注释：<!-- ... -->（未闭合则丢弃剩余内容）。
        if starts_with_ignore_case(&chars, i, "<!--") {
            i = skip_comment(&chars, i + 4);
            continue;
        }
        // doctype / 处理指令等声明。
        if starts_with_ignore_case(&chars, i, "<!") || starts_with_ignore_case(&chars, i, "<?") {
            i = match find_char(&chars, i + 2, '>') {
                Some(end) => end + 1,
                None => len,
            };
            continue;
        }

        let Some(tag) = parse_tag(&chars, i) else {
            push_text(&mut out, "<");
            i += 1;
            continue;
        };
        i = tag.end;

        if tag.closing {
            match tag.name.as_str() {
                "a" => {
                    if let Some((href, mark)) = anchors.pop() {
                        append_anchor_suffix(&mut out, mark, href.as_deref());
                    }
                }
                name => {
                    if let Some(newlines) = closing_block_newlines(name) {
                        push_break(&mut out, newlines);
                    }
                }
            }
            continue;
        }

        // script/style/head 内容整块丢弃（大小写不敏感，未闭合时丢弃到结尾）。
        if matches!(tag.name.as_str(), "script" | "style" | "head") {
            if !tag.self_closing {
                i = skip_raw_element(&chars, i, &tag.name);
            }
            continue;
        }

        match tag.name.as_str() {
            "a" => {
                let href = extract_attr(&tag.attrs, "href");
                anchors.push((href, out.len()));
            }
            "br" => push_hard_break(&mut out),
            "li" => {
                push_break(&mut out, 1);
                out.push_str("- ");
            }
            "hr" => push_break(&mut out, 2),
            name => {
                if let Some(newlines) = opening_block_newlines(name) {
                    push_break(&mut out, newlines);
                }
            }
        }
    }

    // 未闭合的 <a>：也把 URL 补在末尾。
    while let Some((href, mark)) = anchors.pop() {
        append_anchor_suffix(&mut out, mark, href.as_deref());
    }

    normalize_output(&out)
}

struct Tag {
    closing: bool,
    name: String,
    attrs: String,
    self_closing: bool,
    end: usize,
}

fn parse_tag(chars: &[char], start: usize) -> Option<Tag> {
    let len = chars.len();
    let mut j = start + 1;
    let closing = j < len && chars[j] == '/';
    if closing {
        j += 1;
    }
    if j >= len || !chars[j].is_ascii_alphabetic() {
        return None;
    }
    let name_start = j;
    while j < len
        && (chars[j].is_ascii_alphanumeric()
            || chars[j] == '-'
            || chars[j] == ':'
            || chars[j] == '_')
    {
        j += 1;
    }
    let name: String = chars[name_start..j]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    let attrs_start = j;
    let gt = find_tag_end(chars, j)?;
    let mut trimmed_end = gt;
    while trimmed_end > attrs_start && chars[trimmed_end - 1].is_whitespace() {
        trimmed_end -= 1;
    }
    let self_closing = trimmed_end > attrs_start && chars[trimmed_end - 1] == '/';
    let attrs_end = if self_closing {
        trimmed_end - 1
    } else {
        trimmed_end
    };
    let attrs: String = chars[attrs_start..attrs_end].iter().collect();
    Some(Tag {
        closing,
        name,
        attrs,
        self_closing,
        end: gt + 1,
    })
}

/// 找标签结束 `>`，跳过引号内的 `>`。
fn find_tag_end(chars: &[char], start: usize) -> Option<usize> {
    let mut quote: Option<char> = None;
    let mut j = start;
    while j < chars.len() {
        let ch = chars[j];
        match quote {
            Some(q) if ch == q => quote = None,
            Some(_) => {}
            None => {
                if ch == '"' || ch == '\'' {
                    quote = Some(ch);
                } else if ch == '>' {
                    return Some(j);
                }
            }
        }
        j += 1;
    }
    None
}

fn starts_with_ignore_case(chars: &[char], start: usize, needle: &str) -> bool {
    let needle: Vec<char> = needle.chars().collect();
    if start + needle.len() > chars.len() {
        return false;
    }
    chars[start..start + needle.len()]
        .iter()
        .zip(needle.iter())
        .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn find_char(chars: &[char], start: usize, target: char) -> Option<usize> {
    (start..chars.len()).find(|&idx| chars[idx] == target)
}

fn skip_comment(chars: &[char], start: usize) -> usize {
    let len = chars.len();
    let mut j = start;
    while j + 2 < len {
        if chars[j] == '-' && chars[j + 1] == '-' && chars[j + 2] == '>' {
            return j + 3;
        }
        j += 1;
    }
    len
}

/// 跳过 `<name ...> ... </name>` 的内部内容，返回闭合标签之后的位置。
fn skip_raw_element(chars: &[char], start: usize, name: &str) -> usize {
    let len = chars.len();
    let needle: Vec<char> = format!("</{name}").chars().collect();
    let mut j = start;
    while j + needle.len() <= len {
        let matched = chars[j..j + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.to_ascii_lowercase() == *b);
        if matched {
            let after = j + needle.len();
            if after >= len
                || chars[after].is_whitespace()
                || chars[after] == '>'
                || chars[after] == '/'
            {
                return match find_char(chars, after, '>') {
                    Some(gt) => gt + 1,
                    None => len,
                };
            }
        }
        j += 1;
    }
    len
}

fn extract_attr(attrs: &str, target: &str) -> Option<String> {
    let chars: Vec<char> = attrs.chars().collect();
    let len = chars.len();
    let mut i = 0;
    while i < len {
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !chars[i].is_whitespace() && chars[i] != '=' {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name: String = chars[name_start..i]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < len && chars[i] == '=' {
            i += 1;
            while i < len && chars[i].is_whitespace() {
                i += 1;
            }
            if i < len && (chars[i] == '"' || chars[i] == '\'') {
                let quote = chars[i];
                i += 1;
                let value_start = i;
                while i < len && chars[i] != quote {
                    i += 1;
                }
                value = chars[value_start..i].iter().collect();
                if i < len {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < len && !chars[i].is_whitespace() {
                    i += 1;
                }
                value = chars[value_start..i].iter().collect();
            }
        }
        if name == target {
            let decoded = decode_entities(&value);
            return Some(decoded.trim().to_string());
        }
    }
    None
}

fn append_anchor_suffix(out: &mut String, mark: usize, href: Option<&str>) {
    let Some(url) = href.map(str::trim).filter(|url| !url.is_empty()) else {
        return;
    };
    if !is_safe_url(url) {
        return;
    }
    // `mark` 由 `out.len()` 记录，始终位于 UTF-8 字符边界。
    let text = out[mark..].trim().to_string();
    if text.is_empty() {
        out.push_str(url);
    } else if !text.eq_ignore_ascii_case(url) {
        out.push_str(&format!(" ({url})"));
    }
}

fn is_safe_url(url: &str) -> bool {
    let compact: String = url
        .chars()
        .filter(|ch| !ch.is_whitespace() && !ch.is_control())
        .collect::<String>()
        .to_ascii_lowercase();
    !(compact.starts_with("javascript:")
        || compact.starts_with("vbscript:")
        || compact.starts_with("data:"))
}

fn opening_block_newlines(name: &str) -> Option<usize> {
    match name {
        "p" | "div" | "blockquote" | "table" | "ul" | "ol" | "dl" | "pre" | "article"
        | "section" | "header" | "footer" | "main" | "aside" | "figure" | "h1" | "h2" | "h3"
        | "h4" | "h5" | "h6" => Some(2),
        "tr" | "dt" | "dd" => Some(1),
        _ => None,
    }
}

fn closing_block_newlines(name: &str) -> Option<usize> {
    match name {
        "p" | "div" | "blockquote" | "table" | "ul" | "ol" | "dl" | "pre" | "article"
        | "section" | "header" | "footer" | "main" | "aside" | "figure" | "h1" | "h2" | "h3"
        | "h4" | "h5" | "h6" => Some(2),
        "tr" | "li" | "dt" | "dd" => Some(1),
        _ => None,
    }
}

fn trim_trailing_spaces(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
}

fn trailing_newlines(out: &str) -> usize {
    out.chars().rev().take_while(|&ch| ch == '\n').count()
}

/// 确保输出末尾至少有 `min_lines` 个换行（已有更多时保持，最终统一折叠）。
fn push_break(out: &mut String, min_lines: usize) {
    trim_trailing_spaces(out);
    if out.is_empty() {
        return;
    }
    let existing = trailing_newlines(out);
    for _ in existing..min_lines {
        out.push('\n');
    }
}

/// `<br>`：追加一个换行（最多保留一个空行）。
fn push_hard_break(out: &mut String) {
    trim_trailing_spaces(out);
    if out.is_empty() {
        return;
    }
    if trailing_newlines(out) < 2 {
        out.push('\n');
    }
}

/// 追加文本：连续空白（含换行、制表符）折叠为单个空格，行首不产生前导空格。
fn push_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
}

fn normalize_output(raw: &str) -> String {
    let mut result = String::with_capacity(raw.len());
    let mut pending_blank = false;
    for line in raw.split('\n') {
        let line = line.trim();
        if line.is_empty() {
            if !result.is_empty() {
                pending_blank = true;
            }
            continue;
        }
        if !result.is_empty() {
            result.push('\n');
            if pending_blank {
                result.push('\n');
            }
        }
        result.push_str(line);
        pending_blank = false;
    }
    result
}

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        if let Some(semi) = after.find(';') {
            if semi > 1 && semi <= 32 {
                let entity = &after[1..semi];
                if let Some(decoded) = decode_entity(entity) {
                    out.push_str(&decoded);
                    rest = &after[semi + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = &after[1..];
    }
    out.push_str(rest);
    out
}

fn decode_entity(entity: &str) -> Option<String> {
    if let Some(number) = entity.strip_prefix('#') {
        let value = if let Some(hex) = number
            .strip_prefix('x')
            .or_else(|| number.strip_prefix('X'))
        {
            u32::from_str_radix(hex, 16).ok()
        } else {
            number.parse::<u32>().ok()
        }?;
        let decoded = if value == 0 {
            '\u{FFFD}'
        } else {
            char::from_u32(value).unwrap_or('\u{FFFD}')
        };
        return Some(decoded.to_string());
    }
    let decoded = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "laquo" => "«",
        "raquo" => "»",
        "ldquo" => "“",
        "rdquo" => "”",
        "lsquo" => "‘",
        "rsquo" => "’",
        "middot" => "·",
        "bull" => "•",
        "copy" => "©",
        "reg" => "®",
        _ => return None,
    };
    Some(decoded.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_typical_html_and_strips_comments_scripts_styles_head() {
        let html = r#"<!DOCTYPE html>
<html>
<head><title>Ignored title</title><style>body { color: red; }</style></head>
<body>
<!-- hidden comment -->
<SCRIPT type="text/javascript">if (a < b) { alert("x"); }</SCRIPT>
<style>.x > .y { display: none; }</style>
<h1>Hello 世界</h1>
<p>First paragraph with <b>bold</b> text.</p>
<p>Second&nbsp;paragraph &amp; entities.</p>
</body>
</html>"#;
        let text = html_to_text(html);
        assert!(!text.contains("Ignored title"), "{text}");
        assert!(!text.contains("color: red"), "{text}");
        assert!(!text.contains("hidden comment"), "{text}");
        assert!(!text.contains("alert"), "{text}");
        assert!(!text.contains("display: none"), "{text}");
        assert!(text.contains("Hello 世界"), "{text}");
        assert!(text.contains("First paragraph with bold text."), "{text}");
        assert!(text.contains("Second paragraph & entities."), "{text}");
        assert!(text.contains("Hello 世界\n\nFirst"), "{text}");
        assert!(text.contains("text.\n\nSecond"), "{text}");
    }

    #[test]
    fn breaks_blocks_lists_and_links() {
        let html = r#"<div>one</div><div>two</div>
<p>para<br>line2<br/>line3</p>
<ul><li>first</li><li>second</li></ul>
<ol><li>alpha</li></ol>
<hr>
<blockquote>quoted</blockquote>
<table><tr><td>r1</td></tr><tr><td>r2</td></tr></table>"#;
        let text = html_to_text(html);
        assert!(text.contains("one\n\ntwo"), "{text}");
        assert!(text.contains("para\nline2\nline3"), "{text}");
        assert!(text.contains("- first\n- second"), "{text}");
        assert!(text.contains("- alpha"), "{text}");
        assert!(text.contains("quoted"), "{text}");
        assert!(text.contains("r1\nr2"), "{text}");
        // 多余空行折叠为最多一个空行。
        assert!(!text.contains("\n\n\n"), "{text}");

        let links = html_to_text(
            r#"See <a href="https://example.com/page">the page</a> and
               <a href='https://example.com/page'>https://example.com/page</a>
               <a href="javascript:alert(1)">click</a>
               <a href="">empty</a>."#,
        );
        assert!(
            links.contains("See the page (https://example.com/page) and"),
            "{links}"
        );
        // 链接文本与 URL 相同：不重复附加。
        assert_eq!(
            links.matches("https://example.com/page").count(),
            2,
            "{links}"
        );
        assert!(links.contains("click"), "{links}");
        assert!(!links.contains("javascript:"), "{links}");
        assert!(links.contains("empty"), "{links}");
    }

    #[test]
    fn decodes_named_decimal_and_hex_entities() {
        let text = html_to_text(
            "&amp; &lt; &gt; &quot; &#39; &apos; &mdash; &ndash; &hellip; \
             &laquo; &raquo; &ldquo; &rdquo; &lsquo; &rsquo; &middot; &bull; \
             &copy; &reg; &#65; &#x41; &#x1F600; &unknown; &amp;lt;",
        );
        assert!(text.contains("& < > \" ' ' — – …"), "{text}");
        assert!(text.contains("« » “ ” ‘ ’ · • © ®"), "{text}");
        assert!(text.contains("A A 😀"), "{text}");
        assert!(text.contains("&unknown;"), "{text}");
        // 不二次解码：&amp;lt; 应输出 &lt;。
        assert!(text.ends_with("&lt;"), "{text}");
        // 非法码点安全处理，不 panic。
        let invalid = html_to_text("&#0; &#xD800; &#x110000; &#; &#xZZ;");
        assert!(invalid.contains('\u{FFFD}'), "{invalid:?}");
        assert!(!invalid.is_empty());
    }

    #[test]
    fn handles_attributes_with_gt_malformed_and_whitespace_collapse() {
        let html = r#"<a title="a > b" href="https://example.com/x">link</a>
            <p   class="x"   data-y='1 > 0'>  spaced
               text	with    spaces </p>
            <div>unclosed <b>bold <i>nested</div>
            broken < who knows > text & more"#;
        let text = html_to_text(html);
        assert!(text.contains("link (https://example.com/x)"), "{text}");
        assert!(text.contains("spaced text with spaces"), "{text}");
        assert!(text.contains("unclosed bold nested"), "{text}");
        assert!(text.contains("broken < who knows > text & more"), "{text}");
        for tag in ["<a", "<p", "<div", "<b", "<i", "href=", "class="] {
            assert!(!text.contains(tag), "no residual tags ({tag}): {text}");
        }
        assert!(!text.contains("  "), "collapsed spaces: {text:?}");
        assert!(!text.contains("\n\n\n"), "{text}");

        // 未闭合的注释/script 不 panic，且不泄漏其内容。
        assert_eq!(html_to_text("a<!-- unclosed comment"), "a");
        assert_eq!(html_to_text("a<script>alert(1)"), "a");
        assert_eq!(html_to_text("a<STYLE>.x{}"), "a");
    }

    #[test]
    fn plain_text_empty_and_unicode_inputs() {
        assert_eq!(html_to_text(""), "");
        assert_eq!(html_to_text("   "), "");
        assert_eq!(html_to_text("<br><br>"), "");
        assert_eq!(html_to_text("<div></div><p></p>"), "");
        assert_eq!(html_to_text("just plain text"), "just plain text");
        assert_eq!(html_to_text("你好，世界！ 🚀"), "你好，世界！ 🚀");
        assert_eq!(
            html_to_text("<p>中文段落一</p><p>中文段落二</p>"),
            "中文段落一\n\n中文段落二"
        );
        // 孤立 `<` 与不完整标签都安全。
        assert_eq!(html_to_text("1 < 2"), "1 < 2");
        assert_eq!(html_to_text("text <a"), "text <a");
    }
}
