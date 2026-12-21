//! 发信编排（DESIGN.md §4.3 SendMail / §6 CLI / §7 MIME）。
//!
//! - [`build_outgoing`]：读取附件文件（`fs::read`；失败时错误信息包含路径）→ 构造
//!   [`OutgoingMail`] → [`crate::mime::build_mail`]；不触碰网络与凭据；
//! - [`dry_run`]：`--dry-run` 路径，只构造 MIME，不调用 transport；
//! - [`send_message`]：构造 MIME 后经 [`RawMailTransport`] 发送（`SendMail` 不自动重试）。

use std::fs;
use std::path::PathBuf;

use crate::eas::send::send_raw_mail;
use crate::eas::transport::RawMailTransport;
use crate::error::{Error, Result};
use crate::mime::{self, MimeAttachment, OutgoingMail};

/// 发信输入参数（`from` 来自账号配置；附件为本地文件路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendParams {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: bool,
    pub attachments: Vec<PathBuf>,
}

/// 已构造好的待发邮件：解析后的 [`OutgoingMail`] 与 raw MIME 字节。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedMail {
    pub mail: OutgoingMail,
    pub raw_mime: Vec<u8>,
}

/// 读取附件并构造 raw MIME（不联网、不需要凭据）。
pub fn build_outgoing(params: &SendParams) -> Result<PreparedMail> {
    let mut attachments = Vec::with_capacity(params.attachments.len());
    for path in &params.attachments {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                Error::InvalidInput(format!(
                    "attachment path has no valid UTF-8 file name: {}",
                    path.display()
                ))
            })?
            .to_string();
        let data = fs::read(path).map_err(|err| {
            Error::InvalidInput(format!(
                "failed to read attachment {}: {err}",
                path.display()
            ))
        })?;
        attachments.push(MimeAttachment {
            file_name,
            content_type: None,
            data,
        });
    }

    let mail = OutgoingMail {
        from: params.from.clone(),
        to: params.to.clone(),
        cc: params.cc.clone(),
        bcc: params.bcc.clone(),
        subject: params.subject.clone(),
        body: params.body.clone(),
        html: params.html,
        attachments,
    };
    let raw_mime = mime::build_mail(&mail)?;
    Ok(PreparedMail { mail, raw_mime })
}

/// `--dry-run`：只构造 MIME，不调用任何 transport。
pub fn dry_run(params: &SendParams) -> Result<PreparedMail> {
    build_outgoing(params)
}

/// 构造并发送邮件；附件读取或 MIME 校验失败时不会调用 transport。
pub fn send_message(
    transport: &dyn RawMailTransport,
    params: &SendParams,
    save_in_sent_items: bool,
) -> Result<PreparedMail> {
    let prepared = build_outgoing(params)?;
    send_raw_mail(transport, &prepared.raw_mime, save_in_sent_items)?;
    Ok(prepared)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::Path;

    struct MockRawTransport {
        calls: RefCell<Vec<(Vec<u8>, bool)>>,
        fail: bool,
    }

    impl MockRawTransport {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail: false,
            }
        }

        fn failing() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail: true,
            }
        }

        fn calls(&self) -> Vec<(Vec<u8>, bool)> {
            self.calls.borrow().clone()
        }
    }

    impl RawMailTransport for MockRawTransport {
        fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
            self.calls
                .borrow_mut()
                .push((raw_mime.to_vec(), save_in_sent_items));
            if self.fail {
                Err(Error::Protocol("HTTP 500 from EAS server".to_string()))
            } else {
                Ok(())
            }
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("eas-cli-send-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn assert_crlf_only(raw: &[u8]) {
        for (index, &byte) in raw.iter().enumerate() {
            if byte == b'\n' {
                assert!(
                    index > 0 && raw[index - 1] == b'\r',
                    "bare LF at byte {index}"
                );
            }
            if byte == b'\r' {
                assert_eq!(raw.get(index + 1), Some(&b'\n'), "bare CR at byte {index}");
            }
        }
    }

    fn base_params() -> SendParams {
        SendParams {
            from: "alice@example.com".to_string(),
            to: vec!["bob@example.com".to_string()],
            cc: Vec::new(),
            bcc: Vec::new(),
            subject: "Hello".to_string(),
            body: "hello from rust".to_string(),
            html: false,
            attachments: Vec::new(),
        }
    }

    fn decode_attachments(raw: &[u8]) -> Vec<(String, Vec<u8>)> {
        let text = std::str::from_utf8(raw).expect("ascii mime");
        let headers = mime::parse_headers(raw);
        let content_type = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("Content-Type"))
            .map(|(_, value)| value.clone())
            .expect("Content-Type");
        let marker = "boundary=\"";
        let start = content_type.find(marker).expect("boundary") + marker.len();
        let boundary = &content_type[start..start + content_type[start..].find('"').unwrap()];
        let boundary_marker = format!("--{boundary}");
        let mut out = Vec::new();
        for chunk in text.split(&boundary_marker).skip(1) {
            if chunk.starts_with("--") {
                break;
            }
            let chunk = chunk
                .strip_prefix("\r\n")
                .expect("part CRLF")
                .strip_suffix("\r\n")
                .expect("part CRLF end");
            let (headers_text, body) = chunk.split_once("\r\n\r\n").expect("part split");
            let disposition = headers_text
                .split("\r\n")
                .find(|line| {
                    line.to_ascii_lowercase()
                        .starts_with("content-disposition:")
                })
                .unwrap_or("");
            if !disposition.contains("attachment") {
                continue;
            }
            let filename = disposition
                .split("filename=")
                .nth(1)
                .map(|value| value.trim().trim_matches('"').to_string())
                .unwrap_or_default();
            let cleaned: Vec<u8> = body
                .bytes()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            let data = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, cleaned)
                .expect("base64 body");
            out.push((filename, data));
        }
        out
    }

    #[test]
    fn build_outgoing_with_attachment_and_chinese_subject() {
        let dir = TempDir::new("build_ok");
        let data: Vec<u8> = vec![0, 1, 2, 255, 0, 13, 10, b'x'];
        let attachment = dir.join("报告.bin");
        fs::write(&attachment, &data).expect("write attachment");

        let mut params = base_params();
        params.subject = "中文主题 eas-cli".to_string();
        params.html = true;
        params.cc = vec!["carol@example.com".to_string()];
        params.bcc = vec!["hidden@example.com".to_string()];
        params.attachments = vec![attachment];

        let prepared = build_outgoing(&params).expect("build");
        let raw = &prepared.raw_mime;
        assert_crlf_only(raw);
        assert!(raw.is_ascii());
        let text = String::from_utf8(raw.clone()).expect("ascii");
        assert!(text.contains("From: <alice@example.com>"));
        assert!(text.contains("To: <bob@example.com>"));
        assert!(text.contains("Cc: <carol@example.com>"));
        assert!(text.contains("multipart/mixed"));
        assert!(text.contains("text/html; charset=utf-8"));
        // EAS raw SendMail 无独立信封参数：Bcc 必须写入 MIME 头供服务器路由。
        assert!(text.contains("Bcc: <hidden@example.com>"));
        assert_eq!(prepared.mail.attachments.len(), 1);
        assert_eq!(prepared.mail.attachments[0].data, data);

        let attachments = decode_attachments(raw);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].1, data);
        assert!(
            attachments[0].0.contains("=?utf-8?"),
            "{}",
            attachments[0].0
        );
    }

    #[test]
    fn missing_attachment_errors_with_path_and_does_not_call_transport() {
        let dir = TempDir::new("missing_attachment");
        let missing = dir.join("does-not-exist.txt");
        let mut params = base_params();
        params.attachments = vec![missing.clone()];
        let transport = MockRawTransport::new();

        let err = send_message(&transport, &params, true).expect_err("missing attachment");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("does-not-exist.txt"), "{message}");
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn invalid_header_does_not_call_transport() {
        let mut params = base_params();
        params.subject = "hi\r\nBcc: evil@example.com".to_string();
        let transport = MockRawTransport::new();
        let err = send_message(&transport, &params, true).expect_err("invalid subject");
        assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn dry_run_builds_mime_without_calling_transport() {
        let dir = TempDir::new("dry_run");
        let attachment = dir.join("a.txt");
        fs::write(&attachment, b"attachment body").expect("write attachment");

        let transport = MockRawTransport::new();
        let mut params = base_params();
        params.attachments = vec![attachment];
        let prepared = dry_run(&params).expect("dry run");
        assert!(!prepared.raw_mime.is_empty());
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn send_message_passes_parseable_mime_with_crlf_attachment_and_chinese_subject() {
        let dir = TempDir::new("send_ok");
        let data: Vec<u8> = vec![0, 0, 255, 128, 65, 66, 10, 13];
        let attachment = dir.join("附件.txt");
        fs::write(&attachment, &data).expect("write attachment");

        let transport = MockRawTransport::new();
        let mut params = base_params();
        params.subject = "测试主题".to_string();
        params.attachments = vec![Path::new(&attachment).to_path_buf()];

        let prepared = send_message(&transport, &params, true).expect("send");
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].1, "save_in_sent_items must be forwarded");
        assert_eq!(calls[0].0, prepared.raw_mime);
        assert_crlf_only(&calls[0].0);

        let text = String::from_utf8(calls[0].0.clone()).expect("ascii");
        assert!(text.contains("Subject: =?utf-8?"), "{text}");
        assert!(text.contains("multipart/mixed"));
        let attachments = decode_attachments(&calls[0].0);
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].1, data);
        assert!(attachments[0].0.contains("=?utf-8?"));
    }

    #[test]
    fn send_message_honors_save_in_sent_items_false_and_propagates_errors() {
        let transport = MockRawTransport::new();
        let params = base_params();
        send_message(&transport, &params, false).expect("send");
        assert!(!transport.calls()[0].1);

        let transport = MockRawTransport::failing();
        let err = send_message(&transport, &params, true).expect_err("transport failure");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert_eq!(transport.calls().len(), 1);
    }
}
