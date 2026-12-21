//! SendMail（raw MIME over `message/rfc822`，DESIGN.md §4.1 / §4.3）。
//!
//! - [`send_raw_mail`] 负责入参校验后把完整 raw MIME 交给 [`RawMailTransport`]；
//! - 传输实现见 [`crate::eas::transport::Transport::send_mail`]：`Cmd=SendMail`、
//!   `SaveInSentItems=1`、`Content-Type: message/rfc822`、HTTP 200 视为成功、**不自动重试**。

use crate::eas::transport::RawMailTransport;
use crate::error::{Error, Result};

/// 校验 raw MIME 至少包含头部（非空、有 header/body 分隔、首行像 header 字段）。
fn validate_raw_mime(raw_mime: &[u8]) -> Result<()> {
    if raw_mime.is_empty() {
        return Err(Error::InvalidInput(
            "raw MIME message must not be empty".to_string(),
        ));
    }
    let header_end = raw_mime
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .or_else(|| raw_mime.windows(2).position(|window| window == b"\n\n"))
        .ok_or_else(|| {
            Error::InvalidInput("raw MIME message is missing header/body separator".to_string())
        })?;
    if header_end == 0 {
        return Err(Error::InvalidInput(
            "raw MIME message has no headers".to_string(),
        ));
    }
    let first_line = raw_mime[..header_end]
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or(&[]);
    let first_line = first_line.strip_suffix(b"\r").unwrap_or(first_line);
    if first_line.is_empty() || first_line.starts_with(b":") || !first_line.contains(&b':') {
        return Err(Error::InvalidInput(
            "raw MIME message does not start with a header field".to_string(),
        ));
    }
    Ok(())
}

/// 通过 `transport` 发送 raw MIME；`save_in_sent_items` 控制 `SaveInSentItems=1`。
///
/// 发送失败时不重试，错误原样返回（传输层已做凭据脱敏）。
pub fn send_raw_mail(
    transport: &dyn RawMailTransport,
    raw_mime: &[u8],
    save_in_sent_items: bool,
) -> Result<()> {
    validate_raw_mime(raw_mime)?;
    transport.send_mail(raw_mime, save_in_sent_items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockRawTransport {
        calls: RefCell<Vec<(Vec<u8>, bool)>>,
        fail_message: Option<String>,
    }

    impl MockRawTransport {
        fn new() -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail_message: None,
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                fail_message: Some(message.to_string()),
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
            match &self.fail_message {
                Some(message) => Err(Error::Protocol(message.clone())),
                None => Ok(()),
            }
        }
    }

    fn sample_mime() -> Vec<u8> {
        b"From: <alice@example.com>\r\nTo: <bob@example.com>\r\nSubject: hi\r\n\r\nbody\r\n"
            .to_vec()
    }

    #[test]
    fn send_raw_mail_passes_raw_bytes_and_save_flag_to_transport() {
        let transport = MockRawTransport::new();
        let raw = sample_mime();

        send_raw_mail(&transport, &raw, true).expect("send ok");
        send_raw_mail(&transport, &raw, false).expect("send ok");

        let calls = transport.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, raw);
        assert!(calls[0].1);
        assert_eq!(calls[1].0, raw);
        assert!(!calls[1].1);
    }

    #[test]
    fn send_raw_mail_propagates_transport_error_without_retry() {
        let transport = MockRawTransport::failing("HTTP 500 from EAS server");
        let err = send_raw_mail(&transport, &sample_mime(), true).expect_err("should fail");
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert!(err.to_string().contains("HTTP 500"));
        assert_eq!(transport.calls().len(), 1, "must not retry");
    }

    #[test]
    fn send_raw_mail_rejects_empty_or_headerless_mime_before_transport() {
        let transport = MockRawTransport::new();
        let cases: [&[u8]; 5] = [
            b"",
            b"just a body",
            b"\r\nbody",
            b": no header name\r\n\r\nbody",
            b"From: <alice@example.com>\r\n",
        ];
        for raw in cases {
            let err = send_raw_mail(&transport, raw, true).expect_err("should reject");
            assert!(matches!(err, Error::InvalidInput(_)), "got {err:?}");
        }
        assert!(transport.calls().is_empty(), "transport must not be called");
    }

    #[test]
    fn send_raw_mail_accepts_lf_only_header_separator() {
        let transport = MockRawTransport::new();
        let raw = b"From: <alice@example.com>\nTo: <bob@example.com>\n\nbody\n";
        send_raw_mail(&transport, raw, true).expect("send ok");
        assert_eq!(transport.calls()[0].0, raw.to_vec());
    }
}
