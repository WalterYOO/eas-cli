//! ResolveRecipients（GAL 收件人证书查询，P8b）。
//!
//! 请求（ResolveRecipients codepage = 10；每个收件人必须是独立的 `<To>` 元素，
//! 多个地址塞进同一个 `<To>` 时服务器只返回 Status=1 且没有 Response）：
//! ```xml
//! <ResolveRecipients xmlns="ResolveRecipients">
//!   <To>a@example.com</To>
//!   <To>b@example.com</To>
//!   <Options>
//!     <CertificateRetrieval>1</CertificateRetrieval>
//!     <MaxCertificates>5</MaxCertificates>
//!   </Options>
//! </ResolveRecipients>
//! ```
//!
//! 响应：
//! ```text
//! ResolveRecipients.Status = 1
//! Response.To / Response.Status
//!   Recipient { Type, DisplayName, EmailAddress,
//!               Certificates { Status, CertificateCount, Certificate(Base64 DER) } }
//! ```
//!
//! 解析语义：
//! - 空 body、非法 WBXML、缺少根 `ResolveRecipients`、缺少/非法根 `Status`、
//!   根 `Status != 1` 都返回可读的 [`Error::Protocol`]；
//! - 每个 `Response` 必须有非空 `To`（否则明确报错，避免静默丢证书）；
//! - `Recipient` 的 `Type`/`DisplayName`/`EmailAddress` 以及 `Certificates` 的
//!   `Status`/`CertificateCount` 都是可选的；缺失时保留为 `None`；
//! - `Certificate` 文本按严格 base64 解码（允许 ASCII 空白/换行），非法 base64 或空证书
//!   返回可读 [`Error::Protocol`]，不做静默跳过；
//! - 响应中没有 `Response` 的地址不在结果里（外部地址/未配置证书，由服务层视为无证书）。

use std::collections::HashSet;

use base64::Engine;

use crate::eas::status;
use crate::error::{Error, Result};
use crate::wbxml::tokens::PAGE_RESOLVE_RECIPIENTS;
use crate::wbxml::{decode, encode, WbxmlNode};

/// 默认向 GAL 请求的每个收件人最大证书数（DESIGN.md §8.2）。
pub const DEFAULT_MAX_CERTIFICATES: u32 = 5;

/// 归一化并校验单个收件人地址：trim + ASCII 小写；拒绝空地址、控制字符/空白、非法 `@`。
pub fn normalize_email_address(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidInput(
            "recipient email address must not be empty".to_string(),
        ));
    }
    if trimmed
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(Error::InvalidInput(format!(
            "invalid recipient email address (contains whitespace/control character): {trimmed:?}"
        )));
    }
    let mut parts = trimmed.split('@');
    let local = parts.next().unwrap_or("");
    let domain = parts.next();
    if local.is_empty() || domain.map(str::is_empty).unwrap_or(true) || parts.next().is_some() {
        return Err(Error::InvalidInput(format!(
            "invalid recipient email address (expected local@domain): {trimmed:?}"
        )));
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// 归一化地址列表（trim + 小写去重，保持首次出现顺序）；空列表/空地址/非法地址报错。
pub fn normalize_email_list(emails: &[String]) -> Result<Vec<String>> {
    if emails.is_empty() {
        return Err(Error::InvalidInput(
            "at least one recipient email address is required".to_string(),
        ));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(emails.len());
    for raw in emails {
        let normalized = normalize_email_address(raw)?;
        if seen.insert(normalized.clone()) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// 构造 ResolveRecipients 请求的 WBXML 字节（含 4 字节 WBXML 文档头）。
///
/// - 地址先按 [`normalize_email_list`] 归一化（trim + 小写去重，保持原顺序）；
/// - `max_certs` 必须 >= 1；
/// - 每个地址生成一个独立的 `<To>` 元素，随后是
///   `<Options><CertificateRetrieval>1</CertificateRetrieval><MaxCertificates>N</MaxCertificates></Options>`。
pub fn build_resolve_recipients_request(emails: &[String], max_certs: u32) -> Result<Vec<u8>> {
    if max_certs == 0 {
        return Err(Error::InvalidInput(
            "MaxCertificates must be at least 1".to_string(),
        ));
    }
    let addresses = normalize_email_list(emails)?;
    let mut children = Vec::with_capacity(addresses.len() + 1);
    for address in addresses {
        children.push(WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "To", address));
    }
    children.push(WbxmlNode::with_children(
        PAGE_RESOLVE_RECIPIENTS,
        "Options",
        vec![
            WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "CertificateRetrieval", "1"),
            WbxmlNode::text(
                PAGE_RESOLVE_RECIPIENTS,
                "MaxCertificates",
                max_certs.to_string(),
            ),
        ],
    ));
    let root = WbxmlNode::with_children(PAGE_RESOLVE_RECIPIENTS, "ResolveRecipients", children);
    Ok(encode(&root)?)
}

/// 单个 `Recipient/Certificates` 节点。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveCertificates {
    pub status: Option<u16>,
    pub certificate_count: Option<u32>,
    /// 解码后的 X.509 DER 证书（按响应顺序）。
    pub certificates: Vec<Vec<u8>>,
}

/// 单个 `Response/Recipient` 节点。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveRecipient {
    pub recipient_type: Option<String>,
    pub display_name: Option<String>,
    pub email_address: Option<String>,
    pub certificates: Option<ResolveCertificates>,
}

/// 单个 `Response` 节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveResponseEntry {
    pub to: String,
    pub status: Option<u16>,
    pub recipients: Vec<ResolveRecipient>,
}

/// ResolveRecipients 响应解析结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveResponse {
    /// 根 `ResolveRecipients.Status`（成功为 1）。
    pub status: u16,
    pub responses: Vec<ResolveResponseEntry>,
}

/// 解析 ResolveRecipients 响应字节。
///
/// 语义见模块文档；任何协议级异常返回可读 [`Error::Protocol`]。
pub fn parse_resolve_recipients_response(bytes: &[u8]) -> Result<ResolveResponse> {
    if bytes.is_empty() {
        return Err(Error::Protocol(
            "ResolveRecipients response is empty".to_string(),
        ));
    }
    let nodes = decode(bytes).map_err(|err| {
        Error::Protocol(format!("invalid ResolveRecipients WBXML response: {err}"))
    })?;
    let root = nodes
        .iter()
        .find(|node| node.page == PAGE_RESOLVE_RECIPIENTS && node.name == Some("ResolveRecipients"))
        .ok_or_else(|| {
            Error::Protocol(
                "ResolveRecipients response missing ResolveRecipients element".to_string(),
            )
        })?;

    let status_text = root
        .child_named(PAGE_RESOLVE_RECIPIENTS, "Status")
        .and_then(WbxmlNode::text_value)
        .ok_or_else(|| Error::Protocol("ResolveRecipients response missing Status".to_string()))?;
    let status: u16 = status_text.trim().parse().map_err(|_| {
        Error::Protocol(format!(
            "ResolveRecipients response has invalid Status value: {:?}",
            status_text
        ))
    })?;
    status::ensure_success("ResolveRecipients", status)?;

    let mut responses = Vec::new();
    for child in &root.children {
        if child.page != PAGE_RESOLVE_RECIPIENTS || child.name != Some("Response") {
            continue;
        }
        let to = child
            .child_named(PAGE_RESOLVE_RECIPIENTS, "To")
            .and_then(WbxmlNode::text_value)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Error::Protocol("ResolveRecipients Response missing To".to_string()))?
            .to_string();
        let response_status = parse_optional_u16(child, "Status", "ResolveRecipients Response")?;
        let mut recipients = Vec::new();
        for recipient_node in &child.children {
            if recipient_node.page != PAGE_RESOLVE_RECIPIENTS
                || recipient_node.name != Some("Recipient")
            {
                continue;
            }
            let recipient_type = optional_text(recipient_node, "Type");
            let display_name = optional_text(recipient_node, "DisplayName");
            let email_address = optional_text(recipient_node, "EmailAddress");
            let certificates =
                match recipient_node.child_named(PAGE_RESOLVE_RECIPIENTS, "Certificates") {
                    Some(certs_node) => Some(parse_certificates(certs_node)?),
                    None => None,
                };
            recipients.push(ResolveRecipient {
                recipient_type,
                display_name,
                email_address,
                certificates,
            });
        }
        responses.push(ResolveResponseEntry {
            to,
            status: response_status,
            recipients,
        });
    }

    Ok(ResolveResponse { status, responses })
}

fn optional_text(node: &WbxmlNode, name: &str) -> Option<String> {
    node.child_named(PAGE_RESOLVE_RECIPIENTS, name)
        .and_then(WbxmlNode::text_value)
        .map(str::to_string)
}

fn parse_optional_u16(node: &WbxmlNode, name: &str, context: &str) -> Result<Option<u16>> {
    match node
        .child_named(PAGE_RESOLVE_RECIPIENTS, name)
        .and_then(WbxmlNode::text_value)
    {
        None => Ok(None),
        Some(text) => text.trim().parse::<u16>().map(Some).map_err(|_| {
            Error::Protocol(format!(
                "ResolveRecipients {context} has invalid {name} value: {text:?}"
            ))
        }),
    }
}

fn parse_certificates(node: &WbxmlNode) -> Result<ResolveCertificates> {
    let status = parse_optional_u16(node, "Status", "Certificates")?;
    let certificate_count = match node
        .child_named(PAGE_RESOLVE_RECIPIENTS, "CertificateCount")
        .and_then(WbxmlNode::text_value)
    {
        None => None,
        Some(text) => Some(text.trim().parse::<u32>().map_err(|_| {
            Error::Protocol(format!(
                "ResolveRecipients Certificates has invalid CertificateCount value: {text:?}"
            ))
        })?),
    };
    let mut certificates = Vec::new();
    for child in &node.children {
        if child.page != PAGE_RESOLVE_RECIPIENTS || child.name != Some("Certificate") {
            continue;
        }
        let b64 = child.text_value().ok_or_else(|| {
            Error::Protocol(
                "ResolveRecipients Certificate element is empty or not text".to_string(),
            )
        })?;
        let cleaned: String = b64.chars().filter(|ch| !ch.is_ascii_whitespace()).collect();
        if cleaned.is_empty() {
            return Err(Error::Protocol(
                "ResolveRecipients Certificate element is empty".to_string(),
            ));
        }
        let der = base64::engine::general_purpose::STANDARD
            .decode(cleaned.as_bytes())
            .map_err(|err| {
                Error::Protocol(format!(
                    "ResolveRecipients Certificate contains invalid base64: {err}"
                ))
            })?;
        if der.is_empty() {
            return Err(Error::Protocol(
                "ResolveRecipients Certificate decodes to empty data".to_string(),
            ));
        }
        certificates.push(der);
    }
    Ok(ResolveCertificates {
        status,
        certificate_count,
        certificates,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text<'a>(node: &'a WbxmlNode, name: &str) -> Option<&'a str> {
        node.child_named(PAGE_RESOLVE_RECIPIENTS, name)
            .and_then(WbxmlNode::text_value)
    }

    fn certificate_node(b64: &str) -> WbxmlNode {
        WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Certificate", b64)
    }

    fn recipient_node(email: &str, certs: Vec<&str>) -> WbxmlNode {
        let mut children = vec![
            WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Type", "1"),
            WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "DisplayName", "Test User"),
            WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "EmailAddress", email),
        ];
        if !certs.is_empty() {
            let mut cert_children = vec![
                WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                WbxmlNode::text(
                    PAGE_RESOLVE_RECIPIENTS,
                    "CertificateCount",
                    certs.len().to_string(),
                ),
            ];
            for cert in certs {
                cert_children.push(certificate_node(cert));
            }
            children.push(WbxmlNode::with_children(
                PAGE_RESOLVE_RECIPIENTS,
                "Certificates",
                cert_children,
            ));
        }
        WbxmlNode::with_children(PAGE_RESOLVE_RECIPIENTS, "Recipient", children)
    }

    fn response_fixture(status: &str, to: &str, recipients: Vec<WbxmlNode>) -> Vec<u8> {
        let root = WbxmlNode::with_children(
            PAGE_RESOLVE_RECIPIENTS,
            "ResolveRecipients",
            vec![
                WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", status),
                WbxmlNode::with_children(
                    PAGE_RESOLVE_RECIPIENTS,
                    "Response",
                    vec![
                        WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "To", to),
                        WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                    ]
                    .into_iter()
                    .chain(recipients)
                    .collect(),
                ),
            ],
        );
        encode(&root).expect("encode fixture")
    }

    #[test]
    fn build_request_golden_bytes_and_one_to_per_recipient() {
        let request =
            build_resolve_recipients_request(&["a@example.com".into(), "b@example.com".into()], 5)
                .expect("build request");
        let mut expected = vec![0x03, 0x01, 0x6A, 0x00, 0x00, 0x0A, 0x45, 0x50, 0x03];
        expected.extend_from_slice(b"a@example.com");
        expected.extend_from_slice(&[0x00, 0x01, 0x50, 0x03]);
        expected.extend_from_slice(b"b@example.com");
        expected.extend_from_slice(&[0x00, 0x01, 0x4F, 0x51, 0x03, b'1', 0x00, 0x01]);
        expected.extend_from_slice(&[0x53, 0x03, b'5', 0x00, 0x01, 0x01, 0x01]);
        assert_eq!(request, expected);

        let nodes = decode(&request).expect("decode request");
        let root = &nodes[0];
        assert_eq!(root.name, Some("ResolveRecipients"));
        let tos: Vec<_> = root
            .children
            .iter()
            .filter(|node| node.name == Some("To"))
            .map(|node| node.text_value().unwrap().to_string())
            .collect();
        assert_eq!(tos, vec!["a@example.com", "b@example.com"]);
        let options = root
            .child_named(PAGE_RESOLVE_RECIPIENTS, "Options")
            .unwrap();
        assert_eq!(text(options, "CertificateRetrieval"), Some("1"));
        assert_eq!(text(options, "MaxCertificates"), Some("5"));
    }

    #[test]
    fn build_request_normalizes_and_dedupes_while_preserving_order() {
        let request = build_resolve_recipients_request(
            &[
                "  A@Example.COM ".into(),
                "b@example.com".into(),
                "a@example.com".into(),
                " B@example.com".into(),
            ],
            3,
        )
        .expect("build");
        let nodes = decode(&request).expect("decode");
        let root = &nodes[0];
        let tos: Vec<_> = root
            .children
            .iter()
            .filter(|node| node.name == Some("To"))
            .map(|node| node.text_value().unwrap().to_string())
            .collect();
        assert_eq!(tos, vec!["a@example.com", "b@example.com"]);
        let options = root
            .child_named(PAGE_RESOLVE_RECIPIENTS, "Options")
            .unwrap();
        assert_eq!(text(options, "MaxCertificates"), Some("3"));
    }

    #[test]
    fn build_request_rejects_empty_lists_empty_and_invalid_addresses_and_zero_max() {
        assert!(matches!(
            build_resolve_recipients_request(&[], 5),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            build_resolve_recipients_request(&["".into()], 5),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            build_resolve_recipients_request(&["   ".into()], 5),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            build_resolve_recipients_request(&["no-at-sign".into()], 5),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            build_resolve_recipients_request(&["a @example.com".into()], 5),
            Err(Error::InvalidInput(_))
        ));
        assert!(matches!(
            build_resolve_recipients_request(&["a@example.com".into()], 0),
            Err(Error::InvalidInput(_))
        ));
    }

    #[test]
    fn parse_parses_multiple_to_and_multiple_certificates_with_whitespace_base64() {
        let der_one = vec![0x30, 0x01, 0x02, 0x03];
        let der_two = vec![0x30, 0x82, 0x01, 0x00];
        let b64_one = base64::engine::general_purpose::STANDARD.encode(&der_one);
        let b64_two = base64::engine::general_purpose::STANDARD.encode(&der_two);
        let wrapped_two = format!("{}\r\n{}\n", &b64_two[..4], &b64_two[4..]);

        let response = response_fixture(
            "1",
            "Alice@Example.com",
            vec![recipient_node(
                "Alice@Example.com",
                vec![b64_one.as_str(), wrapped_two.as_str()],
            )],
        );
        let parsed = parse_resolve_recipients_response(&response).expect("parse");
        assert_eq!(parsed.status, 1);
        assert_eq!(parsed.responses.len(), 1);
        let entry = &parsed.responses[0];
        assert_eq!(entry.to, "Alice@Example.com");
        assert_eq!(entry.status, Some(1));
        assert_eq!(entry.recipients.len(), 1);
        let recipient = &entry.recipients[0];
        assert_eq!(recipient.recipient_type.as_deref(), Some("1"));
        assert_eq!(recipient.display_name.as_deref(), Some("Test User"));
        assert_eq!(
            recipient.email_address.as_deref(),
            Some("Alice@Example.com")
        );
        let certs = recipient.certificates.as_ref().expect("certificates");
        assert_eq!(certs.status, Some(1));
        assert_eq!(certs.certificate_count, Some(2));
        assert_eq!(certs.certificates, vec![der_one, der_two]);
    }

    #[test]
    fn parse_accepts_recipient_without_certificates_and_empty_responses() {
        let response = response_fixture(
            "1",
            "nobody@example.com",
            vec![recipient_node("nobody@example.com", vec![])],
        );
        let parsed = parse_resolve_recipients_response(&response).expect("parse");
        assert_eq!(parsed.responses.len(), 1);
        assert!(parsed.responses[0].recipients[0].certificates.is_none());

        let empty = encode(&WbxmlNode::with_children(
            PAGE_RESOLVE_RECIPIENTS,
            "ResolveRecipients",
            vec![WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1")],
        ))
        .unwrap();
        let parsed = parse_resolve_recipients_response(&empty).expect("parse empty");
        assert_eq!(parsed.status, 1);
        assert!(parsed.responses.is_empty());
    }

    #[test]
    fn parse_rejects_root_status_error_with_readable_protocol_error() {
        let response = encode(&WbxmlNode::with_children(
            PAGE_RESOLVE_RECIPIENTS,
            "ResolveRecipients",
            vec![WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "2")],
        ))
        .unwrap();
        let err = parse_resolve_recipients_response(&response).expect_err("status error");
        assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
        let message = err.to_string();
        assert!(message.contains("ResolveRecipients"), "message={message}");
        assert!(message.contains("2"), "message={message}");
    }

    #[test]
    fn parse_rejects_invalid_base64_and_empty_certificate() {
        let response = response_fixture(
            "1",
            "a@example.com",
            vec![recipient_node("a@example.com", vec!["not!base64!"])],
        );
        let err = parse_resolve_recipients_response(&response).expect_err("invalid base64");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("base64"), "err={err}");

        let response = response_fixture(
            "1",
            "a@example.com",
            vec![recipient_node("a@example.com", vec![""])],
        );
        let err = parse_resolve_recipients_response(&response).expect_err("empty cert");
        assert!(matches!(err, Error::Protocol(_)));
    }

    #[test]
    fn parse_rejects_empty_invalid_wbxml_missing_root_and_missing_to() {
        assert!(matches!(
            parse_resolve_recipients_response(&[]),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            parse_resolve_recipients_response(&[0x03, 0x01, 0x6A, 0x00, 0xFF]),
            Err(Error::Protocol(_))
        ));
        let other_root = encode(&WbxmlNode::with_children(
            crate::wbxml::tokens::PAGE_FOLDER_HIERARCHY,
            "FolderSync",
            vec![WbxmlNode::text(
                crate::wbxml::tokens::PAGE_FOLDER_HIERARCHY,
                "Status",
                "1",
            )],
        ))
        .unwrap();
        assert!(matches!(
            parse_resolve_recipients_response(&other_root),
            Err(Error::Protocol(_))
        ));

        let response = encode(&WbxmlNode::with_children(
            PAGE_RESOLVE_RECIPIENTS,
            "ResolveRecipients",
            vec![
                WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                WbxmlNode::with_children(PAGE_RESOLVE_RECIPIENTS, "Response", vec![]),
            ],
        ))
        .unwrap();
        let err = parse_resolve_recipients_response(&response).expect_err("missing To");
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("To"), "err={err}");
    }

    /// 字节级硬编码的 ResolveRecipients WBXML 响应夹具（不经过 `wbxml::encode` / token 表）：
    /// 根 Status=1；两个 `<Response>`（Alice 带两张证书，其中第二张 base64 含换行空白；
    /// Bob 无 `<Certificates>`）。字符串一律内联（STR_I=0x03，null 结尾）。
    fn hardcoded_resolve_response_fixture() -> Vec<u8> {
        // WBXML 1.3、publicID 0x6A、charset UTF-8、空字符串表、page 10 = ResolveRecipients。
        let mut bytes = vec![0x03, 0x01, 0x6A, 0x00, 0x00, 0x0A];
        // <ResolveRecipients> (0x05 | 0x40)
        bytes.push(0x45);
        // <Status>1</Status> (0x07 | 0x40)
        bytes.extend_from_slice(&[0x47, 0x03, b'1', 0x00, 0x01]);

        // 第一个 <Response> (0x06 | 0x40)
        bytes.push(0x46);
        // <To>Alice@Example.com</To> (0x10 | 0x40)
        bytes.extend_from_slice(&[0x50, 0x03]);
        bytes.extend_from_slice(b"Alice@Example.com");
        bytes.extend_from_slice(&[0x00, 0x01]);
        // <Status>1</Status>
        bytes.extend_from_slice(&[0x47, 0x03, b'1', 0x00, 0x01]);
        // <Recipient> (0x09 | 0x40)
        bytes.push(0x49);
        // <Type>1</Type> (0x08 | 0x40)
        bytes.extend_from_slice(&[0x48, 0x03, b'1', 0x00, 0x01]);
        // <DisplayName>Alice</DisplayName> (0x0A | 0x40)
        bytes.extend_from_slice(&[0x4A, 0x03]);
        bytes.extend_from_slice(b"Alice");
        bytes.extend_from_slice(&[0x00, 0x01]);
        // <EmailAddress>Alice@Example.com</EmailAddress> (0x0B | 0x40)
        bytes.extend_from_slice(&[0x4B, 0x03]);
        bytes.extend_from_slice(b"Alice@Example.com");
        bytes.extend_from_slice(&[0x00, 0x01]);
        // <Certificates> (0x0C | 0x40)
        bytes.push(0x4C);
        // <Status>1</Status>
        bytes.extend_from_slice(&[0x47, 0x03, b'1', 0x00, 0x01]);
        // <CertificateCount>2</CertificateCount> (0x15 | 0x40)
        bytes.extend_from_slice(&[0x55, 0x03, b'2', 0x00, 0x01]);
        // <Certificate>MAECAw==</Certificate> = DER [0x30, 0x01, 0x02, 0x03] (0x0D | 0x40)
        bytes.extend_from_slice(&[0x4D, 0x03]);
        bytes.extend_from_slice(b"MAECAw==");
        bytes.extend_from_slice(&[0x00, 0x01]);
        // <Certificate>MIIB\r\nAA==\n</Certificate> = DER [0x30, 0x82, 0x01, 0x00]，含换行空白。
        bytes.extend_from_slice(&[0x4D, 0x03]);
        bytes.extend_from_slice(b"MIIB\r\nAA==\n");
        bytes.extend_from_slice(&[0x00, 0x01]);
        bytes.push(0x01); // </Certificates>
        bytes.push(0x01); // </Recipient>
        bytes.push(0x01); // </Response>

        // 第二个 <Response>：Bob 无 Certificates 元素。
        bytes.push(0x46);
        bytes.extend_from_slice(&[0x50, 0x03]);
        bytes.extend_from_slice(b"bob@example.com");
        bytes.extend_from_slice(&[0x00, 0x01]);
        bytes.extend_from_slice(&[0x47, 0x03, b'1', 0x00, 0x01]);
        bytes.push(0x49);
        bytes.extend_from_slice(&[0x48, 0x03, b'1', 0x00, 0x01]);
        bytes.extend_from_slice(&[0x4A, 0x03]);
        bytes.extend_from_slice(b"Bob");
        bytes.extend_from_slice(&[0x00, 0x01]);
        bytes.extend_from_slice(&[0x4B, 0x03]);
        bytes.extend_from_slice(b"bob@example.com");
        bytes.extend_from_slice(&[0x00, 0x01]);
        bytes.push(0x01); // </Recipient>
        bytes.push(0x01); // </Response>
        bytes.push(0x01); // </ResolveRecipients>
        bytes
    }

    #[test]
    fn parse_parses_handwritten_hardcoded_wbxml_fixture() {
        let parsed = parse_resolve_recipients_response(&hardcoded_resolve_response_fixture())
            .expect("parse");
        assert_eq!(parsed.status, 1);
        assert_eq!(parsed.responses.len(), 2);

        let alice = &parsed.responses[0];
        assert_eq!(alice.to, "Alice@Example.com");
        assert_eq!(alice.status, Some(1));
        assert_eq!(alice.recipients.len(), 1);
        let alice_recipient = &alice.recipients[0];
        assert_eq!(alice_recipient.recipient_type.as_deref(), Some("1"));
        assert_eq!(alice_recipient.display_name.as_deref(), Some("Alice"));
        assert_eq!(
            alice_recipient.email_address.as_deref(),
            Some("Alice@Example.com")
        );
        let certs = alice_recipient
            .certificates
            .as_ref()
            .expect("Alice certificates");
        assert_eq!(certs.status, Some(1));
        assert_eq!(certs.certificate_count, Some(2));
        assert_eq!(
            certs.certificates,
            vec![vec![0x30, 0x01, 0x02, 0x03], vec![0x30, 0x82, 0x01, 0x00]]
        );

        let bob = &parsed.responses[1];
        assert_eq!(bob.to, "bob@example.com");
        assert_eq!(bob.status, Some(1));
        assert_eq!(bob.recipients.len(), 1);
        let bob_recipient = &bob.recipients[0];
        assert_eq!(bob_recipient.display_name.as_deref(), Some("Bob"));
        assert_eq!(
            bob_recipient.email_address.as_deref(),
            Some("bob@example.com")
        );
        assert!(bob_recipient.certificates.is_none());
    }

    #[test]
    fn parse_preserves_non_success_response_status() {
        let response = encode(&WbxmlNode::with_children(
            PAGE_RESOLVE_RECIPIENTS,
            "ResolveRecipients",
            vec![
                WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                WbxmlNode::with_children(
                    PAGE_RESOLVE_RECIPIENTS,
                    "Response",
                    vec![
                        WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "To", "a@example.com"),
                        WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "2"),
                    ],
                ),
            ],
        ))
        .unwrap();
        let parsed = parse_resolve_recipients_response(&response).expect("parse");
        assert_eq!(parsed.responses[0].status, Some(2));
    }
}
