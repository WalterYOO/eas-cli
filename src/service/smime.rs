//! S/MIME 收信 service：取 `smime.p7m` / `smime.p7s` 字节并走解密/验签管线（P8a）。
//!
//! 安全约定：
//! - 附件字节优先读取 `attachment.local_path`（存在且可读）；否则通过 ItemOperations Fetch
//!   （幂等）取回，仅在本进程/临时文件（0700/0600，自动清理）中处理，**不写持久 attachments 目录**；
//! - 解密正文只返回给调用方展示，**不写回** `messages.body_text` / `body_state`，也不改变
//!   `attachment.local_path`；DB 其它字段保持不变。

use std::fs;
use std::path::Path;

use crate::config::SmimeConfig;
use crate::eas::item_ops;
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::smime::{
    self, append_warning, CommandRunner, SignerInfo, SmimeKind, SmimeResult, SmimeStatus,
    SmimeVerifyStatus, VerifyOutcome,
};
use crate::store::{Store, StoredAttachment, StoredMessage};

/// S/MIME 处理结果（明文只在内存中，不落库）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmimeOutcome {
    pub result: SmimeResult,
    /// 是否实际发起过 ItemOperations Fetch 取回 S/MIME 附件（包括失败或响应解码失败的尝试；
    /// 使用本地 `local_path` 时为 false，未找到 S/MIME 附件时也为 false）。
    pub fetched: bool,
}

/// 消息是否带有可离线读取的 S/MIME 附件（有 `local_path` 且文件可读）。
pub fn has_local_smime_attachment(message: &StoredMessage) -> bool {
    let Some(kind) = smime::detect_smime(message) else {
        return false;
    };
    match smime::find_smime_attachment(message, kind) {
        Some(attachment) => attachment_local_bytes(attachment).is_some(),
        None => false,
    }
}

fn attachment_local_bytes(attachment: &StoredAttachment) -> Option<Vec<u8>> {
    let path = attachment.local_path.as_deref()?;
    let path = Path::new(path);
    if !path.is_file() {
        return None;
    }
    fs::read(path).ok()
}

struct AttachmentLoad {
    bytes: Result<Vec<u8>>,
    /// 是否实际发起了 ItemOperations Fetch（响应解码失败也算已发起）。
    fetched: bool,
}

fn load_attachment_bytes(
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    attachment: &StoredAttachment,
) -> AttachmentLoad {
    if let Some(bytes) = attachment_local_bytes(attachment) {
        return AttachmentLoad {
            bytes: Ok(bytes),
            fetched: false,
        };
    }
    let request = match item_ops::build_fetch_attachment_request(&attachment.file_reference) {
        Ok(request) => request,
        Err(err) => {
            return AttachmentLoad {
                bytes: Err(err),
                fetched: false,
            }
        }
    };
    let response = match transport.post("ItemOperations", &request, true) {
        Ok(response) => response,
        Err(err) => {
            return AttachmentLoad {
                bytes: Err(Error::Protocol(format!(
                    "failed to fetch S/MIME attachment for message {}: {err}",
                    message.server_id
                ))),
                fetched: true,
            }
        }
    };
    let bytes = item_ops::parse_fetch_attachment_response(&response).map_err(|err| {
        Error::Protocol(format!(
            "failed to decode S/MIME attachment for message {}: {err}",
            message.server_id
        ))
    });
    AttachmentLoad {
        bytes,
        fetched: true,
    }
}

fn body_candidates(body_text: Option<&str>) -> Vec<Vec<u8>> {
    let Some(text) = body_text else {
        return Vec::new();
    };
    let mut candidates = vec![text.as_bytes().to_vec()];
    let normalized = if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text.replace('\n', "\r\n")
    };
    let normalized_bytes = normalized.into_bytes();
    if candidates[0] != normalized_bytes {
        candidates.push(normalized_bytes);
    }
    candidates
}

fn combine_warning(existing: Option<String>, verification: &VerifyOutcome) -> Option<String> {
    match (&existing, &verification.warning) {
        (Some(base), Some(extra)) => Some(append_warning(Some(base.clone()), extra)),
        (None, Some(extra)) => Some(extra.clone()),
        (Some(base), None) => Some(base.clone()),
        (None, None) => None,
    }
}

/// 处理一条已知为 S/MIME 的消息：解密（`smime.p7m`）或验签（`smime.p7s`）。
///
/// - `store` 仅用于保持调用签名一致；**不会**写入或修改 DB（测试断言 DB 未被改写）。
/// - 解密/验签失败不返回 `Err`（除消息不是 S/MIME），而是返回带 `error`/`warning` 的
///   [`SmimeOutcome`]，便于 `read` 降级展示原有提示。
pub fn decrypt_message(
    _store: &Store,
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> Result<SmimeOutcome> {
    let Some(kind) = smime::detect_smime(message) else {
        return Err(Error::InvalidInput(format!(
            "message {} ({}) is not an S/MIME message",
            message.id, message.server_id
        )));
    };
    match kind {
        SmimeKind::Encrypted => Ok(handle_encrypted(transport, message, config, runner)),
        SmimeKind::Signed => Ok(handle_signed(transport, message, config, runner)),
    }
}

fn missing_attachment_outcome(
    kind: SmimeKind,
    message: &StoredMessage,
    fetched: bool,
) -> SmimeOutcome {
    let name = match kind {
        SmimeKind::Encrypted => "smime.p7m",
        SmimeKind::Signed => "smime.p7s",
    };
    SmimeOutcome {
        result: SmimeResult {
            kind,
            status: SmimeStatus::Unverified,
            backend: None,
            signer: None,
            body_text: if kind == SmimeKind::Signed {
                message.body_text.clone()
            } else {
                None
            },
            warning: None,
            error: Some(format!(
                "message {} ({}) has no {name} attachment",
                message.id, message.server_id
            )),
            body_authoritative: false,
        },
        fetched,
    }
}

fn handle_encrypted(
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> SmimeOutcome {
    let Some(attachment) = smime::find_smime_attachment(message, SmimeKind::Encrypted) else {
        return missing_attachment_outcome(SmimeKind::Encrypted, message, false);
    };
    let load = load_attachment_bytes(transport, message, attachment);
    let fetched = load.fetched;
    let bytes = match load.bytes {
        Ok(bytes) => bytes,
        Err(err) => {
            return SmimeOutcome {
                result: SmimeResult::error_result(SmimeKind::Encrypted, err.to_string()),
                fetched,
            }
        }
    };
    let decrypted = match smime::decrypt_p7m_bytes(&bytes, config, runner) {
        Ok(decrypted) => decrypted,
        Err(err) => {
            return SmimeOutcome {
                result: SmimeResult::error_result(
                    SmimeKind::Encrypted,
                    format!("failed to decrypt S/MIME message: {err}"),
                ),
                fetched,
            }
        }
    };
    let inspected = smime::inspect_decrypted_payload(&decrypted.bytes, config, runner);
    let mut warning = inspected.warning;
    let mut error = inspected.error;
    let mut signer: Option<SignerInfo> = None;
    let status = match &inspected.verify {
        Some(verify) => {
            signer = verify.signer.clone();
            warning = combine_warning(warning, verify);
            match verify.status {
                SmimeVerifyStatus::Valid => SmimeStatus::DecryptedAndVerified,
                SmimeVerifyStatus::Invalid => {
                    if let Some(verify_error) = &verify.error {
                        error = Some(append_warning(error, verify_error));
                    } else if error.is_none() {
                        error = Some("signature verification failed".to_string());
                    }
                    SmimeStatus::VerificationFailed
                }
                SmimeVerifyStatus::Unverified => {
                    if let Some(verify_error) = &verify.error {
                        error = Some(append_warning(error, verify_error));
                    }
                    if inspected.body_text.is_some() {
                        SmimeStatus::Decrypted
                    } else {
                        SmimeStatus::Unverified
                    }
                }
            }
        }
        None => {
            if inspected.body_text.is_some() {
                SmimeStatus::Decrypted
            } else if error.is_some() {
                SmimeStatus::Unverified
            } else {
                SmimeStatus::Decrypted
            }
        }
    };
    SmimeOutcome {
        result: SmimeResult {
            kind: SmimeKind::Encrypted,
            status,
            backend: Some(decrypted.backend),
            signer,
            body_text: inspected.body_text,
            warning,
            error,
            body_authoritative: inspected.body_authoritative,
        },
        fetched,
    }
}

fn handle_signed(
    transport: &dyn CommandTransport,
    message: &StoredMessage,
    config: &SmimeConfig,
    runner: &dyn CommandRunner,
) -> SmimeOutcome {
    let Some(attachment) = smime::find_smime_attachment(message, SmimeKind::Signed) else {
        return missing_attachment_outcome(SmimeKind::Signed, message, false);
    };
    let load = load_attachment_bytes(transport, message, attachment);
    let fetched = load.fetched;
    let bytes = match load.bytes {
        Ok(bytes) => bytes,
        Err(err) => {
            return SmimeOutcome {
                result: SmimeResult {
                    kind: SmimeKind::Signed,
                    status: SmimeStatus::Unverified,
                    backend: Some(smime::verify_backend(config)),
                    signer: None,
                    body_text: message.body_text.clone(),
                    warning: None,
                    error: Some(err.to_string()),
                    body_authoritative: false,
                },
                fetched,
            }
        }
    };
    let candidates = body_candidates(message.body_text.as_deref());
    let mut body_text = message.body_text.clone();
    let mut body_authoritative = false;
    let mut parse_warning: Option<String> = None;
    let verify = match smime::opaque_signed_data_der(&bytes) {
        Some(der) => {
            // opaque signedData 一旦识别成功，正文只来自 eContent；即使内容为空/仅附件，
            // 也不能回退到缓存的外部正文或 HTML。
            body_authoritative = true;
            body_text = None;
            let opaque = smime::verify_opaque_signed_data(&der, config, runner);
            if let Some(content) = &opaque.content {
                match smime::body_text_from_content(content) {
                    Ok(text) => body_text = text,
                    Err(message) => {
                        parse_warning =
                            Some(format!("failed to parse signed MIME content: {message}"));
                    }
                }
            }
            opaque.outcome
        }
        None => smime::verify_detached_p7s_candidates(&bytes, &candidates, config, runner),
    };
    let status = match verify.status {
        SmimeVerifyStatus::Valid => SmimeStatus::Verified,
        SmimeVerifyStatus::Invalid => SmimeStatus::VerificationFailed,
        SmimeVerifyStatus::Unverified => SmimeStatus::Unverified,
    };
    let warning = match (parse_warning, verify.warning) {
        (Some(parse), Some(verify_warning)) => Some(format!("{parse}; {verify_warning}")),
        (Some(parse), None) => Some(parse),
        (None, verify_warning) => verify_warning,
    };
    SmimeOutcome {
        result: SmimeResult {
            kind: SmimeKind::Signed,
            status,
            backend: Some(smime::verify_backend(config)),
            signer: verify.signer,
            body_text,
            warning,
            error: verify.error,
            body_authoritative,
        },
        fetched,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Folder;
    use crate::wbxml::{encode, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use crate::smime::{CommandOutput, CommandRunner};
    use crate::store::{NewAttachment, NewMessage};

    const PAGE_IO: u8 = tokens::PAGE_ITEM_OPERATIONS;

    enum MockReply {
        Ok(Vec<u8>),
        Err(String),
    }

    struct MockTransport {
        replies: RefCell<VecDeque<MockReply>>,
        requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
    }

    impl MockTransport {
        fn new(replies: Vec<MockReply>) -> Self {
            Self {
                replies: RefCell::new(VecDeque::from(replies)),
                requests: RefCell::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<(String, Vec<u8>, bool)> {
            self.requests.borrow().clone()
        }
    }

    impl CommandTransport for MockTransport {
        fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
            self.requests
                .borrow_mut()
                .push((cmd.to_string(), body.to_vec(), idempotent));
            match self.replies.borrow_mut().pop_front() {
                Some(MockReply::Ok(bytes)) => Ok(bytes),
                Some(MockReply::Err(message)) => Err(Error::Network(message)),
                None => Err(Error::Network("no reply configured".to_string())),
            }
        }
    }

    type MockHandler<'a> = Box<dyn Fn(&str, &[String]) -> Result<CommandOutput> + 'a>;

    struct MockRunner<'a> {
        calls: RefCell<Vec<Vec<String>>>,
        handler: MockHandler<'a>,
    }

    impl<'a> MockRunner<'a> {
        fn new(handler: impl Fn(&str, &[String]) -> Result<CommandOutput> + 'a) -> Self {
            Self {
                calls: RefCell::new(Vec::new()),
                handler: Box::new(handler),
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.borrow().clone()
        }
    }

    impl<'a> CommandRunner for MockRunner<'a> {
        fn run(
            &self,
            program: &str,
            args: &[String],
            _env: &[(String, String)],
            _stdin: Option<&[u8]>,
            _timeout: Duration,
        ) -> Result<CommandOutput> {
            self.calls.borrow_mut().push(args.to_vec());
            (self.handler)(program, args)
        }
    }

    fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|index| args.get(index + 1))
            .map(String::as_str)
    }

    fn fetch_attachment_response(bytes: &[u8]) -> Vec<u8> {
        use base64::Engine;
        let data = WbxmlNode::text(
            PAGE_IO,
            "Data",
            base64::engine::general_purpose::STANDARD.encode(bytes),
        );
        let properties = WbxmlNode::with_children(PAGE_IO, "Properties", vec![data]);
        let fetch = WbxmlNode::with_children(
            PAGE_IO,
            "Fetch",
            vec![WbxmlNode::text(PAGE_IO, "Status", "1"), properties],
        );
        let root = WbxmlNode::with_children(
            PAGE_IO,
            "ItemOperations",
            vec![
                WbxmlNode::text(PAGE_IO, "Status", "1"),
                WbxmlNode::with_children(PAGE_IO, "Response", vec![fetch]),
            ],
        );
        encode(&root).unwrap()
    }

    struct TempDb {
        dir: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-smime-test-{}-{}-{name}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self { dir }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup(name: &str) -> (TempDb, Store, i64) {
        let db = TempDb::new(name);
        let store = Store::open(&db.dir.join("eas.db")).unwrap();
        let account_id = store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .unwrap();
        let folders = store
            .upsert_folders(
                account_id,
                &[Folder {
                    server_id: "1".to_string(),
                    parent_id: "0".to_string(),
                    display_name: "收件箱".to_string(),
                    folder_type: 2,
                }],
            )
            .unwrap();
        (db, store, folders[0].id)
    }

    fn insert_message(
        store: &Store,
        folder_id: i64,
        server_id: &str,
        body_text: Option<&str>,
        smime: Option<&str>,
        attachments: Vec<NewAttachment>,
    ) -> i64 {
        store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: Some("S/MIME test".to_string()),
                    from_addr: Some("Alice <alice@example.com>".to_string()),
                    to_addrs: vec!["bob@example.com".to_string()],
                    cc_addrs: vec![],
                    received_at: Some("2026-12-20T10:00:00.000Z".to_string()),
                    read: false,
                    importance: 1,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: body_text.map(str::to_string),
                    body_state: if body_text.is_some() {
                        "full".to_string()
                    } else {
                        "missing".to_string()
                    },
                    has_attachments: !attachments.is_empty(),
                    smime: smime.map(str::to_string),
                    attachments,
                    present: crate::eas::models::PresentFields::all(),
                },
            )
            .unwrap()
    }

    fn attachment(display_name: &str, file_reference: &str, size: Option<u32>) -> NewAttachment {
        NewAttachment {
            display_name: Some(display_name.to_string()),
            file_reference: file_reference.to_string(),
            size,
            is_inline: false,
            content_id: None,
        }
    }

    fn pfx_config(pfx: &Path) -> SmimeConfig {
        SmimeConfig {
            pfx_path: Some(pfx.to_path_buf()),
            pfx_password_env: Some("EAS_TEST_PFX_PW".to_string()),
            ca_file: None,
            default_mode: None,
            cert_thumbprint: None,
        }
    }

    fn openssl_verify_config() -> SmimeConfig {
        SmimeConfig {
            pfx_path: Some(PathBuf::from("unused-verify-only.p12")),
            ..SmimeConfig::default()
        }
    }

    fn opaque_signed_p7s(opaque_content: &[u8]) -> Vec<u8> {
        fn der_node(tag: u8, value: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            let len = value.len();
            if len < 0x80 {
                out.push(len as u8);
            } else {
                let bytes = len.to_be_bytes();
                let first = bytes
                    .iter()
                    .position(|byte| *byte != 0)
                    .unwrap_or(bytes.len() - 1);
                let significant = &bytes[first..];
                assert!(significant.len() < 0x80);
                out.push(0x80 | significant.len() as u8);
                out.extend_from_slice(significant);
            }
            out.extend_from_slice(value);
            out
        }
        let oid_data = [
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ];
        let econtent = der_node(0xa0, &der_node(0x04, opaque_content));
        let mut encap_body = oid_data.to_vec();
        encap_body.extend_from_slice(&econtent);
        let encap = der_node(0x30, &encap_body);
        let mut signed_data_body = vec![0x02, 0x01, 0x01, 0x31, 0x00];
        signed_data_body.extend_from_slice(&encap);
        signed_data_body.extend_from_slice(&[0x31, 0x00]);
        let explicit = der_node(0xa0, &der_node(0x30, &signed_data_body));
        let mut content_info_body = vec![
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02,
        ];
        content_info_body.extend_from_slice(&explicit);
        der_node(0x30, &content_info_body)
    }

    fn success_runner(plain: Vec<u8>) -> MockRunner<'static> {
        MockRunner::new(move |_program, args| {
            let out = arg_value(args, "-out").unwrap().to_string();
            if args.first().map(String::as_str) == Some("pkcs12") {
                fs::write(&out, b"PEM").unwrap();
                Ok(CommandOutput::success(Vec::new()))
            } else {
                fs::write(&out, &plain).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            }
        })
    }

    #[test]
    fn decrypt_message_uses_local_p7m_and_does_not_modify_db() {
        let (db, store, folder_id) = setup("local_decrypt");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"fake-p7m-der").unwrap();
        let plain =
            b"Content-Type: text/plain; charset=utf-8\r\n\r\nDecrypted local body\r\n".to_vec();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-local",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(11))],
        );
        let mut message = store.get_message(id).unwrap().unwrap();
        message.attachments[0].local_path = Some(p7m_path.to_string_lossy().into_owned());
        // 把 local_path 记入 DB 以验证不会被改变。
        store
            .update_attachment_local_path(message.attachments[0].id, &p7m_path.to_string_lossy())
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();

        let pfx = db.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        let config = pfx_config(&pfx);
        let runner = success_runner(plain.clone());
        let transport = MockTransport::new(vec![]);

        // 用 process env 走公开入口（设置独立 env 名，测完清理）。
        // 这里直接调用 with_ 变体以免污染进程环境；service 内部用公开入口，改用 env 测试。
        std::env::set_var("EAS_TEST_PFX_PW_SERVICE_LOCAL", "pw");
        let config_with_env = SmimeConfig {
            pfx_password_env: Some("EAS_TEST_PFX_PW_SERVICE_LOCAL".to_string()),
            ..config
        };
        let outcome = decrypt_message(&store, &transport, &message, &config_with_env, &runner)
            .expect("decrypt");
        std::env::remove_var("EAS_TEST_PFX_PW_SERVICE_LOCAL");

        assert!(!outcome.fetched);
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert_eq!(outcome.result.status, SmimeStatus::Decrypted);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Decrypted local body\r\n")
        );
        assert!(outcome.result.error.is_none());
        assert!(transport.requests().is_empty());
        // DB 未被改写：正文仍为空、body_state/attachment.local_path 不变。
        let after = store.get_message(id).unwrap().unwrap();
        assert_eq!(after, before);
        assert!(after.body_text.is_none());
        assert_eq!(after.body_state, "missing");
        assert_eq!(
            after.attachments[0].local_path.as_deref(),
            Some(p7m_path.to_string_lossy().as_ref())
        );
        assert!(has_local_smime_attachment(&message));
    }

    #[test]
    fn decrypt_message_fetches_p7m_when_no_local_copy_without_persisting() {
        let (_db, store, folder_id) = setup("fetch_decrypt");
        let pfx_dir = TempDb::new("fetch_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_FETCH".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        std::env::set_var("EAS_TEST_PFX_PW_FETCH", "pw");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-fetch",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", Some(11))],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();
        assert!(!has_local_smime_attachment(&message));

        let captured_dir: RefCell<Option<PathBuf>> = RefCell::new(None);
        let captured_ref = &captured_dir;
        let runner = MockRunner::new(move |_program, args| {
            if args.first().map(String::as_str) == Some("pkcs12") {
                let out = arg_value(args, "-out").unwrap();
                fs::write(out, b"PEM").unwrap();
                Ok(CommandOutput::success(Vec::new()))
            } else {
                let input = PathBuf::from(arg_value(args, "-in").unwrap());
                assert_eq!(fs::read(&input).unwrap(), b"fetched-p7m-der");
                *captured_ref.borrow_mut() = Some(input.parent().unwrap().to_path_buf());
                let out = arg_value(args, "-out").unwrap();
                fs::write(
                    out,
                    b"Content-Type: text/plain\r\n\r\nFetched decrypted body\r\n",
                )
                .unwrap();
                Ok(CommandOutput::success(Vec::new()))
            }
        });
        let transport = MockTransport::new(vec![MockReply::Ok(fetch_attachment_response(
            b"fetched-p7m-der",
        ))]);
        let outcome = decrypt_message(&store, &transport, &message, &config, &runner)
            .expect("decrypt fetched");
        std::env::remove_var("EAS_TEST_PFX_PW_FETCH");

        assert!(outcome.fetched);
        assert_eq!(outcome.result.status, SmimeStatus::Decrypted);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Fetched decrypted body\r\n")
        );
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ItemOperations");
        assert!(requests[0].2, "attachment fetch must be idempotent");
        let stored = store.get_message(id).unwrap().unwrap();
        assert_eq!(stored, before);
        assert!(stored.attachments[0].local_path.is_none());
        let tmp = captured_dir.borrow().clone().unwrap();
        assert!(!tmp.exists(), "temp dir must be cleaned");
    }

    #[test]
    fn decrypt_message_fetch_failure_returns_error_result_not_panic() {
        let (_db, store, folder_id) = setup("fetch_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-fail",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", None)],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();
        let transport = MockTransport::new(vec![MockReply::Err("network down".to_string())]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("should degrade to outcome error");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        assert!(outcome
            .result
            .error
            .as_deref()
            .unwrap()
            .contains("network down"));
        assert!(
            outcome.fetched,
            "fetch attempt should be recorded even on failure"
        );
        assert!(runner.calls().is_empty());
        assert_eq!(store.get_message(id).unwrap().unwrap(), before);
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn fetch_decode_failure_reports_fetched_attempted() {
        let (_db, store, folder_id) = setup("fetch_decode_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-decode-fail",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "ref-p7m", None)],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![MockReply::Ok(b"not-wbxml".to_vec())]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("decode failure should degrade to error outcome");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        let error = outcome.result.error.as_deref().unwrap();
        assert!(
            error.contains("failed to decode S/MIME attachment"),
            "error={error}"
        );
        assert!(
            outcome.fetched,
            "decode failure still followed a fetch attempt"
        );
        assert_eq!(transport.requests().len(), 1);
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn signed_fetch_failure_reports_fetched_attempted_and_preserves_body() {
        let (_db, store, folder_id) = setup("signed_fetch_fail");
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-fetch-fail",
            Some("existing body"),
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", None)],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![MockReply::Err("network down".to_string())]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("signed fetch failure should degrade");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        assert_eq!(outcome.result.body_text.as_deref(), Some("existing body"));
        assert!(outcome.fetched);
        assert_eq!(transport.requests().len(), 1);
        assert!(outcome
            .result
            .error
            .as_deref()
            .unwrap()
            .contains("network down"));
    }

    #[test]
    fn decrypt_message_without_attachment_reports_error() {
        let (_db, store, folder_id) = setup("no_attachment");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-missing",
            None,
            Some("encrypted"),
            vec![],
        );
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![]);
        let runner = MockRunner::new(|_, _| Err(Error::Protocol("should not run".to_string())));
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("outcome");
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert!(outcome
            .result
            .error
            .as_deref()
            .unwrap()
            .contains("smime.p7m"));
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn decrypt_message_rejects_non_smime_message() {
        let (_db, store, folder_id) = setup("non_smime");
        let id = insert_message(&store, folder_id, "1:plain", Some("hello"), None, vec![]);
        let message = store.get_message(id).unwrap().unwrap();
        let transport = MockTransport::new(vec![]);
        let runner = MockRunner::new(|_, _| Ok(CommandOutput::success(Vec::new())));
        let err = decrypt_message(
            &store,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect_err("non-smime should error");
        assert!(matches!(err, Error::InvalidInput(_)));
    }

    #[test]
    fn missing_local_file_falls_back_to_fetch() {
        let (_db, store, folder_id) = setup("stale_local_path");
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-stale",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(9))],
        );
        // 本地路径指向不存在的文件。
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                "/nonexistent/eas-cli/smime.p7m",
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        assert!(!has_local_smime_attachment(&message));
        let pfx_dir = TempDb::new("stale_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        std::env::set_var("EAS_TEST_PFX_PW_STALE", "pw");
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_STALE".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let transport =
            MockTransport::new(vec![MockReply::Ok(fetch_attachment_response(b"stale-p7m"))]);
        let runner = success_runner(b"plain stale".to_vec());
        let outcome = decrypt_message(&store, &transport, &message, &config, &runner)
            .expect("decrypt fallback");
        std::env::remove_var("EAS_TEST_PFX_PW_STALE");
        assert!(outcome.fetched);
        assert_eq!(outcome.result.body_text.as_deref(), Some("plain stale"));
    }

    #[test]
    fn signed_message_verifies_detached_p7s_and_preserves_body_and_db() {
        let (db, store, folder_id) = setup("signed");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, b"\x30\x82\x01\x00fake-p7s-der").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed",
            Some("Signed body line1\nline2"),
            None,
            vec![attachment("smime.p7s", "ref-p7s", Some(12))],
        );
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                &p7s_path.to_string_lossy(),
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let before = message.clone();
        let seen_content: RefCell<Vec<Vec<u8>>> = RefCell::new(Vec::new());
        let seen_ref = &seen_content;
        let runner = MockRunner::new(move |_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            let content = fs::read(arg_value(args, "-content").unwrap()).unwrap();
            seen_ref.borrow_mut().push(content);
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify signed");
        assert!(!outcome.fetched);
        assert_eq!(outcome.result.kind, SmimeKind::Signed);
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert_eq!(
            outcome.result.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Signed body line1\nline2")
        );
        assert!(outcome.result.warning.is_some());
        assert!(transport.requests().is_empty());
        // 原样正文作为第一个候选。
        assert_eq!(seen_content.borrow()[0], b"Signed body line1\nline2");
        assert_eq!(store.get_message(id).unwrap().unwrap(), before);
    }

    #[test]
    fn signed_message_with_opaque_p7s_verifies_and_extracts_body() {
        let opaque_content = b"Content-Type: text/plain\r\n\r\nOpaque signed body\r\n";
        let p7s = opaque_signed_p7s(opaque_content);

        let (db, store, folder_id) = setup("signed_opaque");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, &p7s).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-opaque",
            None,
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(p7s.len() as u32))],
        );
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                &p7s_path.to_string_lossy(),
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify opaque signed");
        assert!(!outcome.fetched);
        assert_eq!(outcome.result.kind, SmimeKind::Signed);
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(outcome.result.body_authoritative);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Opaque signed body\r\n")
        );
        assert_eq!(
            outcome.result.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
        assert!(outcome.result.warning.unwrap().contains("not verified"));
        assert!(transport.requests().is_empty());
    }

    #[test]
    fn signed_message_with_opaque_p7s_ignores_conflicting_external_body() {
        let opaque_content = b"Content-Type: text/plain\r\n\r\nEmbedded authoritative body\r\n";
        let p7s = opaque_signed_p7s(opaque_content);
        let (db, store, folder_id) = setup("signed_opaque_body");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, &p7s).unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-opaque-body",
            Some("stale external body"),
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(p7s.len() as u32))],
        );
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                &p7s_path.to_string_lossy(),
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            assert!(!args.iter().any(|arg| arg == "-content"));
            fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify opaque signed with external body");
        assert_eq!(outcome.result.status, SmimeStatus::Verified);
        assert!(outcome.result.body_authoritative);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Embedded authoritative body\r\n")
        );
    }

    #[test]
    fn opaque_signed_empty_or_attachment_only_content_is_authoritative_without_body() {
        let multipart_attachment_only = b"Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nYWJj\r\n--b--\r\n";
        let cases: [(&str, &str, &[u8]); 2] = [
            ("signed_opaque_empty", "1:signed-opaque-empty", b""),
            (
                "signed_opaque_attachment_only",
                "1:signed-opaque-att",
                multipart_attachment_only,
            ),
        ];
        for (name, server_id, opaque_content) in cases {
            let p7s = opaque_signed_p7s(opaque_content);
            let (db, store, folder_id) = setup(name);
            let p7s_path = db.dir.join("smime.p7s");
            fs::write(&p7s_path, &p7s).unwrap();
            let id = insert_message(
                &store,
                folder_id,
                server_id,
                Some("stale external body"),
                Some("signed"),
                vec![attachment("smime.p7s", "ref-p7s", Some(p7s.len() as u32))],
            );
            store
                .update_attachment_local_path(
                    store.get_message(id).unwrap().unwrap().attachments[0].id,
                    &p7s_path.to_string_lossy(),
                )
                .unwrap();
            let message = store.get_message(id).unwrap().unwrap();
            let runner = MockRunner::new(move |_program, args| {
                if args.first().map(String::as_str) == Some("pkcs7") {
                    return Ok(CommandOutput::success(
                        b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n"
                            .to_vec(),
                    ));
                }
                fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            });
            let transport = MockTransport::new(vec![]);
            let outcome = decrypt_message(
                &store,
                &transport,
                &message,
                &openssl_verify_config(),
                &runner,
            )
            .expect("verify opaque signed");
            assert_eq!(outcome.result.status, SmimeStatus::Verified, "case={name}");
            assert!(outcome.result.body_authoritative, "case={name}");
            assert_eq!(outcome.result.body_text, None, "case={name}");
        }
    }

    #[test]
    fn signed_message_without_body_is_unverified_not_valid() {
        let (db, store, folder_id) = setup("signed_no_body");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, b"\x30\x82\x01\x00fake-p7s-der").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-nobody",
            None,
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(12))],
        );
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                &p7s_path.to_string_lossy(),
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            assert_eq!(args.first().map(String::as_str), Some("pkcs7"));
            Ok(CommandOutput::success(
                b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
            ))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &openssl_verify_config(),
            &runner,
        )
        .expect("verify signed");
        assert_eq!(outcome.result.status, SmimeStatus::Unverified);
        assert!(outcome.result.status != SmimeStatus::Verified);
        assert!(outcome
            .result
            .warning
            .as_deref()
            .unwrap()
            .contains("not available"));
        assert!(outcome.result.signer.is_some());
        assert_eq!(outcome.result.body_text, None);
        assert!(!outcome.result.body_authoritative);
    }

    #[test]
    fn signed_message_with_failing_signature_reports_failure_with_body() {
        let (db, store, folder_id) = setup("signed_bad");
        let p7s_path = db.dir.join("smime.p7s");
        fs::write(&p7s_path, b"\x30\x82\x01\x00fake-p7s-der").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:signed-bad",
            Some("tampered body"),
            Some("signed"),
            vec![attachment("smime.p7s", "ref-p7s", Some(12))],
        );
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                &p7s_path.to_string_lossy(),
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice\nissuer=CN=CA\n".to_vec(),
                ));
            }
            Ok(CommandOutput::failure(1, b"content verify error".to_vec()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(
            &store,
            &transport,
            &message,
            &SmimeConfig::default(),
            &runner,
        )
        .expect("verify signed");
        assert_eq!(outcome.result.status, SmimeStatus::VerificationFailed);
        assert_eq!(outcome.result.body_text.as_deref(), Some("tampered body"));
        assert!(outcome.result.error.is_some());
    }

    #[test]
    fn encrypted_with_inner_signed_data_reports_decrypted_and_verified() {
        let (db, store, folder_id) = setup("enc_signed");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"p7m").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-signed",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(3))],
        );
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                &p7m_path.to_string_lossy(),
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let pfx_dir = TempDb::new("enc_signed_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        std::env::set_var("EAS_TEST_PFX_PW_ENC_SIGNED", "pw");
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_ENC_SIGNED".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs12") {
                fs::write(arg_value(args, "-out").unwrap(), b"PEM").unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.get(1).map(String::as_str) == Some("-decrypt") {
                fs::write(
                    arg_value(args, "-out").unwrap(),
                    [
                        0x30u8, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07,
                        0x02, 0xa0, 0x03, 0x02, 0x01, 0x00,
                    ],
                )
                .unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(
                arg_value(args, "-out").unwrap(),
                b"Content-Type: text/plain\r\n\r\nInner verified body\r\n",
            )
            .unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(&store, &transport, &message, &config, &runner)
            .expect("decrypt signed inner");
        std::env::remove_var("EAS_TEST_PFX_PW_ENC_SIGNED");
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert_eq!(outcome.result.status, SmimeStatus::DecryptedAndVerified);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Inner verified body\r\n")
        );
        assert!(outcome.result.warning.unwrap().contains("not verified"));
        assert_eq!(
            outcome.result.signer.unwrap().email.as_deref(),
            Some("alice@example.com")
        );
    }

    #[test]
    fn encrypted_with_inner_signed_data_emits_single_chain_warning() {
        let (db, store, folder_id) = setup("enc_signed_warning_once");
        let p7m_path = db.dir.join("smime.p7m");
        fs::write(&p7m_path, b"p7m").unwrap();
        let id = insert_message(
            &store,
            folder_id,
            "1:enc-signed-warning",
            None,
            None,
            vec![attachment("smime.p7m", "ref-p7m", Some(3))],
        );
        store
            .update_attachment_local_path(
                store.get_message(id).unwrap().unwrap().attachments[0].id,
                &p7m_path.to_string_lossy(),
            )
            .unwrap();
        let message = store.get_message(id).unwrap().unwrap();
        let pfx_dir = TempDb::new("enc_signed_warning_pfx");
        let pfx = pfx_dir.dir.join("id.p12");
        fs::write(&pfx, b"p12").unwrap();
        std::env::set_var("EAS_TEST_PFX_PW_ENC_SIGNED_WARNING", "pw");
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_PFX_PW_ENC_SIGNED_WARNING".to_string()),
            ca_file: None,
            default_mode: None,

            cert_thumbprint: None,
        };
        let runner = MockRunner::new(|_program, args| {
            if args.first().map(String::as_str) == Some("pkcs12") {
                fs::write(arg_value(args, "-out").unwrap(), b"PEM").unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.get(1).map(String::as_str) == Some("-decrypt") {
                fs::write(
                    arg_value(args, "-out").unwrap(),
                    [
                        0x30u8, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07,
                        0x02, 0xa0, 0x03, 0x02, 0x01, 0x00,
                    ],
                )
                .unwrap();
                return Ok(CommandOutput::success(Vec::new()));
            }
            if args.first().map(String::as_str) == Some("pkcs7") {
                return Ok(CommandOutput::success(
                    b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n".to_vec(),
                ));
            }
            fs::write(
                arg_value(args, "-out").unwrap(),
                b"Content-Type: text/plain\r\n\r\nInner verified body\r\n",
            )
            .unwrap();
            Ok(CommandOutput::success(Vec::new()))
        });
        let transport = MockTransport::new(vec![]);
        let outcome = decrypt_message(&store, &transport, &message, &config, &runner)
            .expect("decrypt signed inner");
        std::env::remove_var("EAS_TEST_PFX_PW_ENC_SIGNED_WARNING");
        assert_eq!(outcome.result.kind, SmimeKind::Encrypted);
        assert_eq!(outcome.result.status, SmimeStatus::DecryptedAndVerified);
        assert_eq!(
            outcome.result.body_text.as_deref(),
            Some("Inner verified body\r\n")
        );
        let warning = outcome.result.warning.expect("chain warning");
        assert_eq!(
            warning,
            "certificate chain was not verified (no [smime] ca_file configured)"
        );
        assert_eq!(
            warning
                .matches("certificate chain was not verified")
                .count(),
            1
        );
        assert!(!warning.contains("; "));
    }

    #[test]
    fn encrypted_inner_opaque_signed_body_is_authoritative_and_ignores_stale_body() {
        let multipart_attachment_only = b"Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\n--b\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"a.bin\"\r\n\r\nYWJj\r\n--b--\r\n";
        let cases: [(&str, &str, &[u8], Option<&str>); 3] = [
            (
                "enc_inner_opaque_conflict",
                "1:enc-inner-opaque-conflict",
                b"Content-Type: text/plain\r\n\r\nEmbedded verified body\r\n",
                Some("Embedded verified body\r\n"),
            ),
            (
                "enc_inner_opaque_empty",
                "1:enc-inner-opaque-empty",
                b"",
                None,
            ),
            (
                "enc_inner_opaque_attachment",
                "1:enc-inner-opaque-attachment",
                multipart_attachment_only,
                None,
            ),
        ];
        for (name, server_id, opaque_content, expected_body) in cases {
            let (db, store, folder_id) = setup(name);
            let p7m_path = db.dir.join("smime.p7m");
            fs::write(&p7m_path, b"p7m").unwrap();
            let id = insert_message(
                &store,
                folder_id,
                server_id,
                Some("stale external body"),
                Some("encrypted"),
                vec![attachment("smime.p7m", "ref-p7m", Some(3))],
            );
            store
                .update_attachment_local_path(
                    store.get_message(id).unwrap().unwrap().attachments[0].id,
                    &p7m_path.to_string_lossy(),
                )
                .unwrap();
            let message = store.get_message(id).unwrap().unwrap();
            let pfx = db.dir.join("id.p12");
            fs::write(&pfx, b"p12").unwrap();
            let env_name = format!("EAS_TEST_PFX_PW_{}", name.to_ascii_uppercase());
            std::env::set_var(&env_name, "pw");
            let config = SmimeConfig {
                pfx_path: Some(pfx),
                pfx_password_env: Some(env_name.clone()),
                ca_file: None,
                default_mode: None,

                cert_thumbprint: None,
            };
            let opaque_p7s = opaque_signed_p7s(opaque_content);
            let runner = MockRunner::new(move |_program, args| {
                if args.first().map(String::as_str) == Some("pkcs12") {
                    fs::write(arg_value(args, "-out").unwrap(), b"PEM").unwrap();
                    return Ok(CommandOutput::success(Vec::new()));
                }
                if args.get(1).map(String::as_str) == Some("-decrypt") {
                    fs::write(arg_value(args, "-out").unwrap(), &opaque_p7s).unwrap();
                    return Ok(CommandOutput::success(Vec::new()));
                }
                if args.first().map(String::as_str) == Some("pkcs7") {
                    return Ok(CommandOutput::success(
                        b"subject=CN=Alice, emailAddress=alice@example.com\nissuer=CN=CA\n"
                            .to_vec(),
                    ));
                }
                fs::write(arg_value(args, "-out").unwrap(), opaque_content).unwrap();
                Ok(CommandOutput::success(Vec::new()))
            });
            let transport = MockTransport::new(vec![]);
            let outcome = decrypt_message(&store, &transport, &message, &config, &runner)
                .expect("decrypt inner opaque");
            std::env::remove_var(&env_name);
            assert_eq!(
                outcome.result.status,
                SmimeStatus::DecryptedAndVerified,
                "case={name}"
            );
            assert!(outcome.result.body_authoritative, "case={name}");
            assert_eq!(
                outcome.result.body_text.as_deref(),
                expected_body,
                "case={name}"
            );
            assert!(
                !outcome
                    .result
                    .body_text
                    .as_deref()
                    .unwrap_or("")
                    .contains("stale"),
                "case={name}"
            );
        }
    }
}
