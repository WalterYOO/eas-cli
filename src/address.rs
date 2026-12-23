//! 共享 RFC 地址列表解析（DESIGN.md §7.3）。
//!
//! 输出**裸 addr-spec** 并保留原大小写；仅去重/自身比较由调用方用
//! `to_ascii_lowercase()` 处理。支持 `Name <addr>`、`"Doe, John" <addr>`、
//! `<addr>`、裸 `addr`、引号内逗号/转义引号、多地址逗号分隔；不支持
//! RFC 5322 group / 注释语法（出现按 invalid 处理）。

use crate::mime::validate_bare_address;

/// 地址列表解析结果：合法裸地址与非法原始项（调用方按场景决定 warning 或报错）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedAddressList {
    pub addresses: Vec<String>,
    pub invalid: Vec<String>,
}

/// 解析地址列表字符串。空串/空白/纯逗号返回空列表（不算非法）。
pub fn parse_address_list(input: &str) -> ParsedAddressList {
    let mut result = ParsedAddressList::default();
    for item in split_address_items(input) {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        match parse_single_item(trimmed) {
            Some(address) => result.addresses.push(address),
            None => result.invalid.push(trimmed.to_string()),
        }
    }
    result
}

/// 把一行输入按顶层逗号拆成多个地址项（引号内与尖括号内的逗号不拆）。
pub(crate) fn split_address_items(input: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut escaped = false;
    let mut in_angle = false;
    for ch in input.chars() {
        if in_quotes {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_quotes = true;
                current.push(ch);
            }
            '<' => {
                in_angle = true;
                current.push(ch);
            }
            '>' => {
                in_angle = false;
                current.push(ch);
            }
            ',' if !in_angle => {
                items.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }
    items.push(current);
    items
}

fn parse_single_item(item: &str) -> Option<String> {
    if item.chars().any(|ch| ch.is_control()) {
        return None;
    }
    if has_group_or_comment_syntax(item) {
        return None;
    }
    let mut in_quotes = false;
    let mut escaped = false;
    let mut open_angle: Option<usize> = None;
    let mut close_angle: Option<usize> = None;
    for (index, ch) in item.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '<' => {
                if open_angle.is_some() {
                    return None;
                }
                open_angle = Some(index);
            }
            '>' => {
                if close_angle.is_some() {
                    return None;
                }
                close_angle = Some(index);
            }
            _ => {}
        }
    }
    if in_quotes {
        return None;
    }
    match (open_angle, close_angle) {
        (None, None) => {
            if item.contains(['"', '(', ')', ':', ';']) {
                return None;
            }
            validate_bare_address("address", item).ok()?;
            Some(item.to_string())
        }
        (Some(open), Some(close)) => {
            if close < open {
                return None;
            }
            if !item[close + 1..].trim().is_empty() {
                return None;
            }
            let address = item[open + 1..close].trim();
            let display = item[..open].trim();
            if !display.is_empty() && !valid_display_name(display) {
                return None;
            }
            if address.contains(['<', '>']) {
                return None;
            }
            validate_bare_address("address", address).ok()?;
            Some(address.to_string())
        }
        _ => None,
    }
}

fn has_group_or_comment_syntax(item: &str) -> bool {
    let mut in_quotes = false;
    let mut escaped = false;
    for ch in item.chars() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            '(' | ')' | ':' | ';' => return true,
            _ => {}
        }
    }
    false
}

fn valid_display_name(display: &str) -> bool {
    if display.starts_with('"') {
        let Some(inner) = display.strip_prefix('"') else {
            return false;
        };
        let mut chars = inner.chars();
        let mut unescaped = String::new();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => match chars.next() {
                    Some(next) if next == '"' || next == '\\' => unescaped.push(next),
                    _ => return false,
                },
                '"' => {
                    closed = true;
                    break;
                }
                _ => unescaped.push(ch),
            }
        }
        if !closed || !chars.as_str().trim().is_empty() {
            return false;
        }
        !unescaped
            .chars()
            .any(|ch| ch.is_control() || ch == '<' || ch == '>')
    } else {
        !display.chars().any(|ch| {
            ch.is_control() || matches!(ch, '<' | '>' | '"' | ',' | '(' | ')' | ':' | ';')
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bare_quoted_and_multiple_addresses_preserving_case() {
        let parsed = parse_address_list(
            "Alice@Example.com, \"Doe, John\" <John.Doe@Example.com>, Bob <bob@example.com>, <carol@example.com>",
        );
        assert!(parsed.invalid.is_empty(), "{parsed:?}");
        assert_eq!(
            parsed.addresses,
            vec![
                "Alice@Example.com",
                "John.Doe@Example.com",
                "bob@example.com",
                "carol@example.com"
            ]
        );
    }

    #[test]
    fn handles_escaped_quotes_and_empty_input() {
        let parsed = parse_address_list("\"Doe \\\"Jr\\\" John\" <john@example.com>");
        assert!(parsed.invalid.is_empty(), "{parsed:?}");
        assert_eq!(parsed.addresses, vec!["john@example.com"]);
        assert!(parse_address_list("").addresses.is_empty());
        assert!(parse_address_list("  , , ").addresses.is_empty());
    }

    #[test]
    fn rejects_comment_parentheses_even_inside_angle_brackets_but_allows_quoted_display_name() {
        let parsed = parse_address_list(
            "\"Name (x)\" <a@example.com>, <a(comment)@example.com>, <b@example.com(comment)>, c@example.com",
        );
        assert_eq!(parsed.addresses, vec!["a@example.com", "c@example.com"]);
        assert_eq!(parsed.invalid.len(), 2, "{parsed:?}");
        assert_eq!(parsed.invalid[0], "<a(comment)@example.com>");
        assert_eq!(parsed.invalid[1], "<b@example.com(comment)>");
    }

    #[test]
    fn rejects_group_comment_and_malformed_items() {
        let parsed = parse_address_list(
            "group: a@example.com;, bad@, (comment) c@example.com, d@example.com, Name <bad>",
        );
        assert_eq!(parsed.addresses, vec!["d@example.com"]);
        assert_eq!(parsed.invalid.len(), 4, "{parsed:?}");
    }
}
