//! `--agent` 结构化 JSON 渲染（DESIGN.md §6.1.4 / P15e）。
//!
//! 输出 schema v1（`schema_version: 1`、`body.format: "eas-blocks-v1"`）：
//! 稳定顺序、无 ANSI、无原始 HTML/CSS；所有文本经共享净化后再序列化。
//! 兼容规则：破坏性变更必须递增 `schema_version` 并同步升级 `body.format`；
//! v1 内只做可选字段/新 block type 的追加，消费者应忽略未知字段/跳过未知 block type。

use serde::Serialize;

use crate::html_doc::{DocBlock, DocBlockKind, DocSpan};
use crate::render::{
    normalize_rfc3339_utc, parse_address_parts, sanitize_inline, sanitize_multiline,
    AttachmentEntry, AttachmentSource, ReadContent,
};
use crate::smime::{SmimeBackend, SmimeKind, SmimeResult, SmimeStatus};

pub const SCHEMA_VERSION: u32 = 1;
pub const BODY_FORMAT: &str = "eas-blocks-v1";

#[derive(Debug, Serialize)]
pub struct AgentOutput {
    pub schema_version: u32,
    pub id: i64,
    pub folder: String,
    pub server_id: String,
    pub subject: String,
    pub from: AgentAddress,
    pub to: Vec<AgentAddress>,
    pub cc: Vec<AgentAddress>,
    pub date: Option<String>,
    pub body: AgentBody,
    pub links: Vec<AgentLink>,
    pub attachments: Vec<AgentAttachment>,
    pub inline_images: Vec<AgentAttachment>,
    pub smime: Option<AgentSmime>,
    pub warnings: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct AgentAddress {
    pub name: Option<String>,
    pub address: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AgentBody {
    pub format: &'static str,
    pub blocks: Vec<AgentBlock>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentBlock {
    Paragraph {
        text: String,
        #[serde(skip_serializing_if = "is_false")]
        quoted: bool,
    },
    List {
        ordered: bool,
        items: Vec<String>,
        #[serde(skip_serializing_if = "is_false")]
        quoted: bool,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        spans: Vec<AgentSpan>,
        #[serde(skip_serializing_if = "is_false")]
        quoted: bool,
    },
    Image {
        name: String,
        content_id: Option<String>,
        alt: String,
        #[serde(skip_serializing_if = "is_false")]
        quoted: bool,
    },
    Code {
        text: String,
        #[serde(skip_serializing_if = "is_false")]
        quoted: bool,
    },
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize)]
pub struct AgentSpan {
    pub row: usize,
    pub col: usize,
    pub rowspan: usize,
    pub colspan: usize,
}

#[derive(Debug, Serialize)]
pub struct AgentLink {
    pub text: String,
    pub url: String,
}

#[derive(Debug, Serialize)]
pub struct AgentAttachment {
    pub id: Option<i64>,
    pub name: String,
    pub size: u64,
    pub inline: bool,
    pub content_id: Option<String>,
    pub source: AttachmentSource,
    pub index: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct AgentSmime {
    pub kind: SmimeKind,
    pub status: SmimeStatus,
    pub backend: Option<SmimeBackend>,
    pub signer: Option<AgentSigner>,
    pub warning: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct AgentSigner {
    pub subject: Option<String>,
    pub issuer: Option<String>,
    pub email: Option<String>,
}

/// 构建 `--agent` 输出值（便于测试直接断言/序列化）。
pub fn build_agent_output(content: &ReadContent) -> AgentOutput {
    let message = &content.message;
    let folder = if content.folder_name.trim().is_empty() {
        content.folder_id.to_string()
    } else {
        content.folder_name.clone()
    };
    let subject = message
        .subject
        .as_deref()
        .map(sanitize_inline)
        .unwrap_or_default();
    let from = match message.from_addr.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let (name, address) = parse_address_parts(raw);
            AgentAddress { name, address }
        }
        _ => AgentAddress {
            name: None,
            address: None,
        },
    };
    let to = message
        .to_addrs
        .iter()
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| {
            let (name, address) = parse_address_parts(raw);
            AgentAddress { name, address }
        })
        .collect();
    let cc = message
        .cc_addrs
        .iter()
        .filter(|raw| !raw.trim().is_empty())
        .map(|raw| {
            let (name, address) = parse_address_parts(raw);
            AgentAddress { name, address }
        })
        .collect();

    let date = normalize_rfc3339_utc(message.received_at.as_deref());

    let blocks = content
        .ast
        .blocks
        .iter()
        .filter_map(|block| convert_block(content, block))
        .collect();

    let links = content
        .links()
        .iter()
        .map(|link| AgentLink {
            text: sanitize_inline(&link.text),
            url: sanitize_inline(&link.url),
        })
        .filter(|link| !link.url.is_empty())
        .collect();

    let attachments = content.attachments.iter().map(convert_attachment).collect();
    let inline_images = content
        .inline_images
        .iter()
        .map(convert_attachment)
        .collect();

    let smime = content.smime.as_ref().map(project_smime);

    AgentOutput {
        schema_version: SCHEMA_VERSION,
        id: message.id,
        folder: sanitize_inline(&folder),
        server_id: sanitize_inline(&message.server_id),
        subject,
        from,
        to,
        cc,
        date,
        body: AgentBody {
            format: BODY_FORMAT,
            blocks,
        },
        links,
        attachments,
        inline_images,
        smime,
        warnings: content
            .warnings
            .iter()
            .map(|warning| sanitize_inline(warning))
            .filter(|warning| !warning.is_empty())
            .collect(),
        truncated: content.truncated,
    }
}

/// 序列化为完整 JSON 字符串；出错时不产生半截输出（调用方仅在 `Ok` 时写 stdout）。
pub fn render_agent_json(content: &ReadContent) -> crate::error::Result<String> {
    let output = build_agent_output(content);
    serde_json::to_string_pretty(&output).map_err(|err| {
        crate::error::Error::Config(format!("failed to serialize agent JSON: {err}"))
    })
}

fn convert_attachment(entry: &AttachmentEntry) -> AgentAttachment {
    AgentAttachment {
        id: entry.id,
        name: sanitize_inline(&entry.name),
        size: entry.size,
        inline: entry.inline,
        content_id: entry.content_id.as_deref().map(sanitize_inline),
        source: entry.source,
        index: entry.index,
    }
}

fn project_smime(result: &SmimeResult) -> AgentSmime {
    AgentSmime {
        kind: result.kind,
        status: result.status,
        backend: result.backend,
        signer: result.signer.as_ref().map(|signer| AgentSigner {
            subject: signer.subject.as_deref().map(sanitize_inline),
            issuer: signer.issuer.as_deref().map(sanitize_inline),
            email: signer.email.as_deref().map(sanitize_inline),
        }),
        warning: result.warning.as_deref().map(sanitize_inline),
        error: result.error.as_deref().map(sanitize_inline),
    }
}

fn convert_block(content: &ReadContent, block: &DocBlock) -> Option<AgentBlock> {
    let quoted = block.quoted || block.quote_depth > 0;
    match &block.kind {
        DocBlockKind::Paragraph { spans } => {
            let text = sanitize_multiline(&spans_text(spans));
            if text.trim().is_empty() {
                return None;
            }
            Some(AgentBlock::Paragraph { text, quoted })
        }
        DocBlockKind::List { ordered, items } => {
            let items: Vec<String> = items
                .iter()
                .map(|item| sanitize_multiline(&spans_text(&item.spans)))
                .filter(|item| !item.trim().is_empty())
                .collect();
            if items.is_empty() {
                return None;
            }
            Some(AgentBlock::List {
                ordered: *ordered,
                items,
                quoted,
            })
        }
        DocBlockKind::Table(table) => {
            let headers: Vec<String> = table
                .headers
                .iter()
                .map(|cell| sanitize_inline(cell))
                .collect();
            let rows: Vec<Vec<String>> = table
                .rows
                .iter()
                .map(|row| row.iter().map(|cell| sanitize_inline(cell)).collect())
                .collect();
            let spans: Vec<AgentSpan> = table
                .spans
                .iter()
                .map(|span| AgentSpan {
                    row: span.row,
                    col: span.col,
                    rowspan: span.rowspan,
                    colspan: span.colspan,
                })
                .collect();
            Some(AgentBlock::Table {
                headers,
                rows,
                spans,
                quoted,
            })
        }
        DocBlockKind::Image(image) => {
            let name = sanitize_inline(&content.image_display_name(image));
            let content_id = image
                .content_id
                .as_deref()
                .and_then(crate::html_doc::normalize_content_id)
                .map(|cid| sanitize_inline(&cid));
            let alt = sanitize_inline(&image.alt);
            Some(AgentBlock::Image {
                name,
                content_id,
                alt,
                quoted,
            })
        }
        DocBlockKind::Code { text } => {
            let text = sanitize_multiline(text);
            if text.trim().is_empty() {
                return None;
            }
            Some(AgentBlock::Code { text, quoted })
        }
    }
}

fn spans_text(spans: &[DocSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        out.push_str(&span.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::test_support::{content_with_html, stored_message};
    use crate::render::{build_read_content, ReadContentInput};
    use crate::smime::{
        InnerMime, InnerPart, SignerInfo, SmimeBackend, SmimeKind, SmimeResult, SmimeStatus,
    };
    use crate::store::StoredAttachment;
    use serde_json::Value;

    fn message_attachment(
        id: i64,
        name: Option<&str>,
        size: u32,
        inline: bool,
        cid: Option<&str>,
    ) -> StoredAttachment {
        StoredAttachment {
            id,
            display_name: name.map(str::to_string),
            file_reference: format!("ref-{id}"),
            size: Some(size),
            is_inline: inline,
            content_id: cid.map(str::to_string),
            local_path: None,
        }
    }

    #[test]
    fn outputs_schema_v1_with_stable_blocks_links_and_attachments() {
        let mut message = stored_message();
        message.subject = Some("示例主题\x1b[31m".to_string());
        message.to_addrs = vec![
            "收件人示例 <recipient@example.com>".to_string(),
            "   ".to_string(),
        ];
        message.cc_addrs = vec!["malformed <addr".to_string()];
        message.attachments = vec![message_attachment(
            101,
            Some("image-1.jpg"),
            12345,
            true,
            Some("cid-example-1"),
        )];
        let html = r#"
            <p>第一段 <b>粗体</b> <a href="https://example.com/a">示例链接</a></p>
            <ol><li>item 1</li><li>item 2</li></ol>
            <blockquote><p>引用内容</p></blockquote>
            <table>
              <thead><tr><th>列 A</th><th>列 B</th></tr></thead>
              <tbody><tr><td colspan="2">合并</td></tr></tbody>
            </table>
            <p><img src="cid:cid-example-1" alt="示意"></p>
        "#;
        let mut content = content_with_html(Some(html), None, message);
        content.truncated = true;
        content.warnings.push("截断\x1b[2J警告".to_string());
        let json = render_agent_json(&content).unwrap();
        assert_eq!(json, render_agent_json(&content).unwrap());
        assert!(!json.contains('\x1b'));
        assert!(!json.contains("<p>"));
        assert!(!json.contains("<table"));
        assert!(!json.contains("font-weight"));
        let value: Value = serde_json::from_str(&json).unwrap();
        let obj = value.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "attachments",
                "body",
                "cc",
                "date",
                "folder",
                "from",
                "id",
                "inline_images",
                "links",
                "schema_version",
                "server_id",
                "smime",
                "subject",
                "to",
                "truncated",
                "warnings",
            ]
        );
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["id"], 101);
        assert_eq!(value["folder"], "Inbox");
        assert_eq!(value["server_id"], "1:EXAMPLE");
        assert_eq!(value["subject"], "示例主题");
        assert_eq!(value["from"]["name"], "发件人示例");
        assert_eq!(value["from"]["address"], "sender@example.com");
        assert_eq!(value["to"].as_array().unwrap().len(), 1);
        assert_eq!(value["to"][0]["name"], "收件人示例");
        assert_eq!(value["cc"][0]["name"], Value::Null);
        assert_eq!(value["cc"][0]["address"], "malformed <addr");
        assert_eq!(value["date"], "2026-01-01T19:04:05Z");
        assert_eq!(value["body"]["format"], BODY_FORMAT);
        assert_eq!(value["truncated"], true);
        assert_eq!(value["smime"], Value::Null);
        assert!(value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("截断警告")));
        assert_eq!(value["links"][0]["text"], "示例链接");
        assert_eq!(value["links"][0]["url"], "https://example.com/a");
        assert_eq!(value["attachments"][0]["id"], 101);
        assert_eq!(value["attachments"][0]["name"], "image-1.jpg");
        assert_eq!(value["attachments"][0]["size"], 12345);
        assert_eq!(value["attachments"][0]["inline"], true);
        assert_eq!(value["attachments"][0]["content_id"], "cid-example-1");
        assert_eq!(value["attachments"][0]["source"], "message");
        assert!(value["attachments"][0]
            .as_object()
            .unwrap()
            .contains_key("index"));
        assert_eq!(value["attachments"][0]["index"], Value::Null);
        assert_eq!(value["inline_images"].as_array().unwrap().len(), 1);
        assert_eq!(value["inline_images"][0]["name"], "image-1.jpg");

        let blocks = value["body"]["blocks"].as_array().unwrap();
        let paragraph = blocks
            .iter()
            .find(|block| {
                block["type"] == "paragraph" && block["text"].as_str().unwrap().contains("第一段")
            })
            .unwrap();
        assert_eq!(paragraph["text"], "第一段 粗体 示例链接");
        assert!(paragraph.get("quoted").is_none());
        let list = blocks.iter().find(|block| block["type"] == "list").unwrap();
        assert_eq!(list["ordered"], true);
        assert_eq!(list["items"], serde_json::json!(["item 1", "item 2"]));
        assert!(blocks
            .iter()
            .any(|block| block["type"] == "paragraph" && block["quoted"] == true));
        let table = blocks
            .iter()
            .find(|block| block["type"] == "table")
            .unwrap();
        assert_eq!(table["headers"], serde_json::json!(["列 A", "列 B"]));
        assert_eq!(table["rows"], serde_json::json!([["合并", "合并"]]));
        assert_eq!(
            table["spans"],
            serde_json::json!([{"row": 0, "col": 0, "rowspan": 1, "colspan": 2}])
        );
        let image = blocks
            .iter()
            .find(|block| block["type"] == "image")
            .unwrap();
        assert_eq!(image["name"], "image-1.jpg");
        assert_eq!(image["content_id"], "cid-example-1");
        assert_eq!(image["alt"], "示意");
    }

    #[test]
    fn fallback_fields_for_missing_values_and_unparseable_date() {
        let mut message = stored_message();
        message.subject = None;
        message.from_addr = None;
        message.to_addrs = Vec::new();
        message.cc_addrs = Vec::new();
        message.received_at = Some("not-a-date".to_string());
        let content = build_read_content(ReadContentInput {
            folder_name: String::new(),
            folder_id: 7,
            message,
            authoritative_inner: false,
            smime: None,
            extra_warnings: Vec::new(),
            truncated: false,
        });
        let value = serde_json::to_value(build_agent_output(&content)).unwrap();
        assert_eq!(value["subject"], "");
        assert_eq!(value["folder"], "7");
        assert_eq!(
            value["from"],
            serde_json::json!({"name": null, "address": null})
        );
        assert_eq!(value["to"], serde_json::json!([]));
        assert_eq!(value["cc"], serde_json::json!([]));
        assert_eq!(value["date"], Value::Null);
        assert_eq!(value["body"]["blocks"], serde_json::json!([]));
        assert_eq!(value["attachments"], serde_json::json!([]));
        assert_eq!(value["inline_images"], serde_json::json!([]));
        assert!(value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|warning| warning.as_str().unwrap().contains("no body")));
    }

    #[test]
    fn smime_inner_projection_is_independent_and_keeps_inner_attachments() {
        let mut message = stored_message();
        message.smime = Some("encrypted".to_string());
        message.attachments = vec![message_attachment(9, Some("outer.txt"), 3, false, None)];
        let png = b"\x89PNG\r\n\x1a\nfake-png".to_vec();
        let inner = InnerMime {
            html: Some("<p>内层正文</p><p><img src=\"cid:INNER-CID\" alt=\"图\"></p>".to_string()),
            text: Some("plain fallback".to_string()),
            inline_parts: vec![InnerPart {
                content_id: Some("inner-cid".to_string()),
                filename: Some("内嵌.png".to_string()),
                mime: "image/png".to_string(),
                size: png.len(),
                data: png,
            }],
            attachments: vec![InnerPart {
                content_id: None,
                filename: None,
                mime: "application/pdf".to_string(),
                size: 4,
                data: b"%PDF".to_vec(),
            }],
            warnings: vec!["inner warning".to_string()],
            part_order: Vec::new(),
        };
        let smime = SmimeResult {
            kind: SmimeKind::Encrypted,
            status: SmimeStatus::Decrypted,
            backend: Some(SmimeBackend::OpensslPfx),
            signer: Some(SignerInfo {
                subject: Some("CN=Example".to_string()),
                issuer: Some("CN=CA".to_string()),
                email: Some("sender@example.com".to_string()),
            }),
            body_text: Some("legacy body text".to_string()),
            warning: Some("smime warning".to_string()),
            error: None,
            body_authoritative: true,
            inner: Some(inner),
        };
        let content = build_read_content(ReadContentInput {
            message,
            folder_name: "Inbox".to_string(),
            folder_id: 7,
            authoritative_inner: true,
            smime: Some(smime),
            extra_warnings: Vec::new(),
            truncated: false,
        });
        let json = render_agent_json(&content).unwrap();
        assert!(!json.contains("legacy body text"));
        assert!(!json.contains("body_text"));
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value["smime"],
            serde_json::json!({
                "kind": "encrypted",
                "status": "decrypted",
                "backend": "openssl_pfx",
                "signer": {
                    "subject": "CN=Example",
                    "issuer": "CN=CA",
                    "email": "sender@example.com"
                },
                "warning": "smime warning",
                "error": null
            })
        );
        let attachments = value["attachments"].as_array().unwrap();
        assert_eq!(attachments.len(), 3);
        // 外层附件保留；权威内层模式下附件按内层遍历顺序追加。
        assert_eq!(attachments[0]["source"], "message");
        assert_eq!(attachments[0]["index"], Value::Null);
        assert_eq!(attachments[1]["source"], "smime_inner");
        assert_eq!(attachments[1]["id"], Value::Null);
        assert_eq!(attachments[1]["index"], 0);
        assert_eq!(attachments[1]["name"], "内嵌.png");
        assert_eq!(attachments[1]["inline"], true);
        assert_eq!(attachments[1]["content_id"], "inner-cid");
        assert_eq!(attachments[2]["source"], "smime_inner");
        assert_eq!(attachments[2]["id"], Value::Null);
        assert_eq!(attachments[2]["index"], 1);
        assert_eq!(attachments[2]["name"], "attachment-1");
        assert_eq!(attachments[2]["inline"], false);
        assert_eq!(value["inline_images"].as_array().unwrap().len(), 1);
        assert_eq!(value["inline_images"][0]["source"], "smime_inner");
        assert_eq!(value["inline_images"][0]["name"], "内嵌.png");
        let blocks = value["body"]["blocks"].as_array().unwrap();
        assert!(blocks
            .iter()
            .any(|block| block["type"] == "paragraph" && block["text"] == "内层正文"));
        // 内层 warnings 进入顶层 warnings；无 HTML 提示不出现。
        let warnings = value["warnings"].as_array().unwrap();
        assert!(warnings.iter().any(|warning| warning == "inner warning"));
        assert!(warnings.iter().any(|warning| warning == "smime warning"));
    }

    #[test]
    fn schema_constants_are_v1_blocks() {
        assert_eq!(SCHEMA_VERSION, 1);
        assert_eq!(BODY_FORMAT, "eas-blocks-v1");
        // 兼容规则：消费者应忽略未知字段/跳过未知 block type 而不崩溃。
        let mut value = serde_json::json!({
            "schema_version": 1,
            "body": {"format": "eas-blocks-v1", "blocks": [{"type": "future-block", "x": 1}]},
            "future_field": true
        });
        assert_eq!(value["schema_version"], 1);
        let blocks = value["body"]["blocks"].as_array_mut().unwrap();
        let known: Vec<&Value> = blocks
            .iter()
            .filter(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("paragraph" | "list" | "table" | "image" | "code")
                )
            })
            .collect();
        assert!(known.is_empty());
    }
}
