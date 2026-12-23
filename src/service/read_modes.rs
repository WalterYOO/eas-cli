//! P15 读信模式（默认 human / `--agent` / `--open`）共享的数据流编排
//! （DESIGN.md §6.1.1 / §6.1.6）。
//!
//! 策略摘要：
//! - 非 S/MIME 与顶层 detached 签名：以 HTML 为目标载体，`body_html` 缺失/为空或
//!   `html_state != full`（或 `--fetch`）就 Fetch 外层 Type=2；错误降级 warning，
//!   本地无可用内容时认证错误继续向上返回。
//! - 顶层加密 / top-level opaque signedData / 内层 signed：按 CMS 结构判定为权威内层，
//!   绝不 Fetch 外层 Type=2，也绝不回退外层缓存正文；`--fetch` 绕过本地附件缓存重取。
//! - 顶层 detached 签名：外层正文 + 外层候选正文验签；`--fetch` 强制刷新外层后重新验签。

use crate::error::{Error, Result};
use crate::render::{self, ReadContent, ReadContentInput};
use crate::service::read::{self, FetchOutcome};
use crate::service::smime::{
    self as smime_service, SignedStructure, SmimeBytes, SmimeLoadMode, SmimeOutcome,
};
use crate::smime::{self, SmimeKind, SmimeResult};
use crate::store::{MessageIdentity, Store, StoredMessage, BODY_STATE_PARTIAL};

/// P15 读信流程依赖的服务端口；生产实现连真实 Transport/凭据/后端，测试可离线注入。
pub trait P15Services {
    /// Fetch 外层 HTML（`BodyPreference Type=2`）。凭据解析失败返回 `Error::Auth`；
    /// 其余网络/协议错误由实现按现有 `read` 行为转 warning（也可返回对应错误由编排降级）。
    fn fetch_outer_html(
        &self,
        store: &Store,
        expected: &MessageIdentity,
        message: &mut StoredMessage,
        force_fetch: bool,
    ) -> Result<FetchOutcome>;

    /// 按指定策略加载 S/MIME 附件字节；身份校验失败返回 `Err`。
    fn load_smime_bytes(
        &self,
        store: &Store,
        expected: &MessageIdentity,
        message: &StoredMessage,
        kind: SmimeKind,
        mode: SmimeLoadMode,
    ) -> Result<SmimeBytes>;

    /// 解密已加载的 `smime.p7m` 字节。
    fn decrypt_encrypted(&self, bytes: &[u8], fetched: bool) -> SmimeOutcome;

    /// 使用给定消息（外层正文候选）与已加载的 `smime.p7s` 字节验签。
    fn verify_signed(&self, message: &StoredMessage, bytes: &[u8], fetched: bool) -> SmimeOutcome;

    /// 构造 S/MIME 错误结果。
    fn smime_error_result(
        &self,
        kind: SmimeKind,
        message: &StoredMessage,
        error: &str,
    ) -> SmimeResult;
}

fn local_content_available(message: &StoredMessage, kind: Option<SmimeKind>) -> bool {
    let body_text = message
        .body_text
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty());
    let body_html = message
        .body_html
        .as_deref()
        .is_some_and(|html| !html.is_empty());
    let local_smime = kind.is_some() && smime_service::has_local_smime_attachment(message);
    body_text || body_html || local_smime
}

/// 外层 HTML Fetch 编排：需要时才请求；认证失败但有本地内容时降级 warning；
/// 网络/协议错误同样降级 warning；身份/数据库等错误继续上抛。
fn fetch_outer_with_degrade(
    services: &dyn P15Services,
    store: &Store,
    expected: &MessageIdentity,
    message: &mut StoredMessage,
    force_fetch: bool,
    kind: Option<SmimeKind>,
) -> Result<FetchOutcome> {
    if !read::needs_p15_html_fetch(message, force_fetch) {
        read::require_message_exact(store, expected)?;
        return Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: None,
        });
    }
    match services.fetch_outer_html(store, expected, message, force_fetch) {
        Ok(outcome) => Ok(outcome),
        Err(Error::Auth(err)) if local_content_available(message, kind) => Ok(FetchOutcome {
            fetched: false,
            truncated: false,
            warning: Some(format!(
                "failed to resolve credentials while fetching HTML body: {err}; showing locally cached content"
            )),
        }),
        Err(err @ Error::Auth(_)) => Err(err),
        Err(err @ (Error::Network(_) | Error::Protocol(_) | Error::Wbxml(_))) => {
            Ok(FetchOutcome {
                fetched: false,
                truncated: false,
                warning: Some(format!(
                    "failed to fetch HTML body for message {}: {err}; keeping locally cached content",
                    message.server_id
                )),
            })
        }
        Err(err) => Err(err),
    }
}

fn outer_truncated(message: &StoredMessage, fetch_truncated: bool) -> bool {
    if fetch_truncated {
        return true;
    }
    let html_available = message
        .body_html
        .as_deref()
        .is_some_and(|html| !html.is_empty());
    if html_available {
        message.html_state == BODY_STATE_PARTIAL
    } else {
        message.body_state == BODY_STATE_PARTIAL
    }
}

fn push_warning(warnings: &mut Vec<String>, warning: Option<String>) {
    if let Some(warning) = warning {
        if !warning.trim().is_empty() {
            warnings.push(warning);
        }
    }
}

/// P15 读信模式主入口：解析正文、S/MIME 内层、附件与 warnings，产出共享渲染视图。
pub fn load_p15_content(
    store: &Store,
    expected: &MessageIdentity,
    force_fetch: bool,
    services: &dyn P15Services,
) -> Result<ReadContent> {
    let mut current = read::require_message_exact(store, expected)?;
    let kind = smime::detect_smime(&current);
    let mut warnings: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut authoritative_inner = false;
    let mut smime_result: Option<SmimeResult> = None;

    match kind {
        Some(SmimeKind::Encrypted) => {
            authoritative_inner = true;
            let outcome = load_encrypted_p15(services, store, expected, &current, force_fetch)?;
            smime_result = Some(outcome.result);
        }
        Some(SmimeKind::Signed) => {
            let Some(_) = smime::find_smime_attachment(&current, SmimeKind::Signed) else {
                let outcome =
                    smime_service::missing_attachment_outcome(SmimeKind::Signed, &current, false);
                let fetch = fetch_outer_with_degrade(
                    services,
                    store,
                    expected,
                    &mut current,
                    force_fetch,
                    kind,
                )?;
                push_warning(&mut warnings, fetch.warning.clone());
                truncated = outer_truncated(&current, fetch.truncated);
                smime_result = Some(outcome.result);
                return finish_content(
                    store,
                    current,
                    authoritative_inner,
                    smime_result,
                    warnings,
                    truncated,
                );
            };

            let initial = services.load_smime_bytes(
                store,
                expected,
                &current,
                SmimeKind::Signed,
                SmimeLoadMode::LocalPreferred,
            )?;
            let initial_fetched = initial.fetched;
            let initial_from_local = initial.from_local;
            match initial.bytes {
                Ok(bytes) => {
                    let structure =
                        smime_service::classify_signed_bytes(&bytes, smime::MAX_MIME_TOTAL_BYTES);
                    match structure {
                        SignedStructure::Authoritative => {
                            authoritative_inner = true;
                            let outcome = authoritative_signed_outcome(
                                services,
                                store,
                                expected,
                                &current,
                                &bytes,
                                initial_fetched,
                                initial_from_local,
                                force_fetch,
                            )?;
                            smime_result = Some(outcome.result);
                        }
                        SignedStructure::Detached | SignedStructure::Invalid => {
                            // 顶层 detached / 无效签名结构：外层正文；--fetch 强制刷新外层后重新验签。
                            let fetch = fetch_outer_with_degrade(
                                services,
                                store,
                                expected,
                                &mut current,
                                force_fetch,
                                kind,
                            )?;
                            push_warning(&mut warnings, fetch.warning.clone());
                            truncated = outer_truncated(&current, fetch.truncated);
                            let outcome = services.verify_signed(&current, &bytes, initial_fetched);
                            smime_result = Some(outcome.result);
                        }
                    }
                }
                Err(err) => {
                    // 无法取得签名附件字节：保留外层正文 + 验签错误。
                    let fetch = fetch_outer_with_degrade(
                        services,
                        store,
                        expected,
                        &mut current,
                        force_fetch,
                        kind,
                    )?;
                    push_warning(&mut warnings, fetch.warning.clone());
                    truncated = outer_truncated(&current, fetch.truncated);
                    smime_result = Some(services.smime_error_result(
                        SmimeKind::Signed,
                        &current,
                        &err.to_string(),
                    ));
                }
            }
        }
        None => {
            let fetch = fetch_outer_with_degrade(
                services,
                store,
                expected,
                &mut current,
                force_fetch,
                kind,
            )?;
            push_warning(&mut warnings, fetch.warning.clone());
            truncated = outer_truncated(&current, fetch.truncated);
        }
    }

    finish_content(
        store,
        current,
        authoritative_inner,
        smime_result,
        warnings,
        truncated,
    )
}

fn finish_content(
    store: &Store,
    current: StoredMessage,
    authoritative_inner: bool,
    smime_result: Option<SmimeResult>,
    warnings: Vec<String>,
    truncated: bool,
) -> Result<ReadContent> {
    let folder = store.folder_by_id(current.folder_id)?.ok_or_else(|| {
        Error::Db(format!(
            "message {} references missing folder {}",
            current.id, current.folder_id
        ))
    })?;
    let folder_id = current.folder_id;
    let folder_name = folder.name;
    Ok(render::build_read_content(ReadContentInput {
        message: current,
        folder_name,
        folder_id,
        authoritative_inner,
        smime: smime_result,
        extra_warnings: warnings,
        truncated,
    }))
}

fn load_encrypted_p15(
    services: &dyn P15Services,
    store: &Store,
    expected: &MessageIdentity,
    message: &StoredMessage,
    force_fetch: bool,
) -> Result<SmimeOutcome> {
    if !force_fetch {
        let loaded = services.load_smime_bytes(
            store,
            expected,
            message,
            SmimeKind::Encrypted,
            SmimeLoadMode::LocalPreferred,
        )?;
        let fetched = loaded.fetched;
        return Ok(match loaded.bytes {
            Ok(bytes) => services.decrypt_encrypted(&bytes, fetched),
            Err(err) => SmimeOutcome {
                result: services.smime_error_result(
                    SmimeKind::Encrypted,
                    message,
                    &err.to_string(),
                ),
                fetched,
            },
        });
    }

    // --fetch：先尝试本地旧附件，用于网络重取/解密失败时的可用结果回退；绝不联网。
    let local_loaded = services.load_smime_bytes(
        store,
        expected,
        message,
        SmimeKind::Encrypted,
        SmimeLoadMode::LocalOnly,
    )?;
    let old_outcome = match local_loaded.bytes {
        Ok(bytes) => Some(services.decrypt_encrypted(&bytes, false)),
        Err(_) => None,
    };
    let old_usable = old_outcome
        .as_ref()
        .filter(|outcome| smime_service::smime_result_usable(&outcome.result))
        .cloned();

    let loaded = services.load_smime_bytes(
        store,
        expected,
        message,
        SmimeKind::Encrypted,
        SmimeLoadMode::NetworkOnly,
    )?;
    let fetched = loaded.fetched;
    match loaded.bytes {
        Ok(bytes) => {
            let new_outcome = services.decrypt_encrypted(&bytes, fetched);
            if smime_service::smime_result_usable(&new_outcome.result) {
                Ok(new_outcome)
            } else if let Some(old) = old_usable {
                let reason =
                    new_outcome.result.error.clone().unwrap_or_else(|| {
                        "S/MIME decryption produced no usable result".to_string()
                    });
                Ok(smime_service::with_result_warning(
                    old,
                    &format!(
                        "failed to decrypt refetched S/MIME attachment for message {}: {}; using previously cached S/MIME result",
                        message.server_id, reason
                    ),
                ))
            } else if new_outcome.result.error.is_none() {
                Ok(smime_service::with_result_warning(
                    new_outcome,
                    &format!(
                        "failed to decrypt refetched S/MIME attachment for message {}; decryption produced no usable result",
                        message.server_id
                    ),
                ))
            } else {
                Ok(new_outcome)
            }
        }
        Err(err) => {
            if let Some(old) = old_usable {
                return Ok(smime_service::with_result_warning(
                    old,
                    &format!(
                        "failed to refetch S/MIME attachment for message {}: {}; using previously cached S/MIME result",
                        message.server_id, err
                    ),
                ));
            }
            Ok(SmimeOutcome {
                result: services.smime_error_result(
                    SmimeKind::Encrypted,
                    message,
                    &format!(
                        "failed to refetch S/MIME attachment for message {}: {err}",
                        message.server_id
                    ),
                ),
                fetched,
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn authoritative_signed_outcome(
    services: &dyn P15Services,
    store: &Store,
    expected: &MessageIdentity,
    message: &StoredMessage,
    initial_bytes: &[u8],
    initial_fetched: bool,
    initial_from_local: bool,
    force_fetch: bool,
) -> Result<SmimeOutcome> {
    if !force_fetch || !initial_from_local {
        return Ok(services.verify_signed(message, initial_bytes, initial_fetched));
    }
    // --fetch 且本地缓存被用于分类：计算旧结果作为回退，再强制网络重取并重验。
    let old_outcome = services.verify_signed(message, initial_bytes, false);
    let old_usable = smime_service::smime_result_usable(&old_outcome.result).then_some(old_outcome);

    let loaded = services.load_smime_bytes(
        store,
        expected,
        message,
        SmimeKind::Signed,
        SmimeLoadMode::NetworkOnly,
    )?;
    let fetched = loaded.fetched;
    match loaded.bytes {
        Ok(bytes) => {
            let new_outcome = services.verify_signed(message, &bytes, fetched);
            if smime_service::smime_result_usable(&new_outcome.result) {
                Ok(new_outcome)
            } else if let Some(old) = old_usable {
                let reason =
                    new_outcome.result.error.clone().unwrap_or_else(|| {
                        "S/MIME verification produced no usable result".to_string()
                    });
                Ok(smime_service::with_result_warning(
                    old,
                    &format!(
                        "failed to verify refetched S/MIME attachment for message {}: {}; using previously cached S/MIME result",
                        message.server_id, reason
                    ),
                ))
            } else {
                Ok(smime_service::with_result_warning(
                    new_outcome,
                    &format!(
                        "failed to verify refetched S/MIME attachment for message {}; no usable S/MIME result",
                        message.server_id
                    ),
                ))
            }
        }
        Err(err) => {
            if let Some(old) = old_usable {
                return Ok(smime_service::with_result_warning(
                    old,
                    &format!(
                        "failed to refetch S/MIME attachment for message {}: {}; using previously cached S/MIME result",
                        message.server_id, err
                    ),
                ));
            }
            Ok(SmimeOutcome {
                result: services.smime_error_result(
                    SmimeKind::Signed,
                    message,
                    &format!(
                        "failed to refetch S/MIME attachment for message {}: {err}",
                        message.server_id
                    ),
                ),
                fetched,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::{Folder, PresentFields};
    use crate::error::{Error, Result};
    use crate::service::smime::{SmimeBytes, SmimeLoadMode, SmimeOutcome};
    use crate::smime::{InnerMime, SmimeKind, SmimeResult, SmimeStatus};
    use crate::store::{NewAttachment, NewMessage};
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    type FetchFn =
        Box<dyn Fn(&Store, &MessageIdentity, &mut StoredMessage, bool) -> Result<FetchOutcome>>;
    type LoadFn = Box<dyn Fn(SmimeKind, SmimeLoadMode) -> Result<SmimeBytes>>;
    type DecryptFn = Box<dyn Fn(&[u8], bool) -> SmimeOutcome>;
    type VerifyFn = Box<dyn Fn(&StoredMessage, &[u8], bool) -> SmimeOutcome>;
    type ErrorFn = Box<dyn Fn(SmimeKind, &StoredMessage, &str) -> SmimeResult>;

    struct MockP15 {
        fetch_calls: RefCell<Vec<bool>>,
        fetch: RefCell<FetchFn>,
        load_calls: RefCell<Vec<(SmimeKind, SmimeLoadMode)>>,
        load: RefCell<LoadFn>,
        decrypt: RefCell<DecryptFn>,
        verify: RefCell<VerifyFn>,
        error_result: RefCell<ErrorFn>,
    }

    impl MockP15 {
        fn new() -> Self {
            Self {
                fetch_calls: RefCell::new(Vec::new()),
                fetch: RefCell::new(Box::new(|_, _, _, _| {
                    Ok(FetchOutcome {
                        fetched: false,
                        truncated: false,
                        warning: None,
                    })
                })),
                load_calls: RefCell::new(Vec::new()),
                load: RefCell::new(Box::new(|_, _| {
                    Ok(SmimeBytes {
                        bytes: Err(Error::Config("no mock bytes".to_string())),
                        fetched: false,
                        from_local: false,
                    })
                })),
                decrypt: RefCell::new(Box::new(|_, fetched| SmimeOutcome {
                    result: SmimeResult::error_result(SmimeKind::Encrypted, "no mock decrypt"),
                    fetched,
                })),
                verify: RefCell::new(Box::new(|_, _, fetched| SmimeOutcome {
                    result: SmimeResult::error_result(SmimeKind::Signed, "no mock verify"),
                    fetched,
                })),
                error_result: RefCell::new(Box::new(|kind, _, error| {
                    SmimeResult::error_result(kind, error.to_string())
                })),
            }
        }
    }

    impl P15Services for MockP15 {
        fn fetch_outer_html(
            &self,
            store: &Store,
            expected: &MessageIdentity,
            message: &mut StoredMessage,
            force_fetch: bool,
        ) -> Result<FetchOutcome> {
            self.fetch_calls.borrow_mut().push(force_fetch);
            (self.fetch.borrow())(store, expected, message, force_fetch)
        }

        fn load_smime_bytes(
            &self,
            _store: &Store,
            _expected: &MessageIdentity,
            _message: &StoredMessage,
            kind: SmimeKind,
            mode: SmimeLoadMode,
        ) -> Result<SmimeBytes> {
            self.load_calls.borrow_mut().push((kind, mode));
            (self.load.borrow())(kind, mode)
        }

        fn decrypt_encrypted(&self, bytes: &[u8], fetched: bool) -> SmimeOutcome {
            (self.decrypt.borrow())(bytes, fetched)
        }

        fn verify_signed(
            &self,
            message: &StoredMessage,
            bytes: &[u8],
            fetched: bool,
        ) -> SmimeOutcome {
            (self.verify.borrow())(message, bytes, fetched)
        }

        fn smime_error_result(
            &self,
            kind: SmimeKind,
            message: &StoredMessage,
            error: &str,
        ) -> SmimeResult {
            (self.error_result.borrow())(kind, message, error)
        }
    }

    struct TempDb {
        dir: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-read-modes-test-{}-{}-{name}",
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

    fn attachment(display_name: &str, file_reference: &str, size: Option<u32>) -> NewAttachment {
        NewAttachment {
            display_name: Some(display_name.to_string()),
            file_reference: file_reference.to_string(),
            size,
            is_inline: false,
            content_id: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_message(
        store: &Store,
        folder_id: i64,
        server_id: &str,
        body_text: Option<&str>,
        body_state: &str,
        html: Option<(&str, &str)>,
        smime: Option<&str>,
        attachments: Vec<NewAttachment>,
    ) -> (StoredMessage, MessageIdentity) {
        let id = store
            .upsert_message(
                folder_id,
                &NewMessage {
                    server_id: server_id.to_string(),
                    subject: Some("Test".to_string()),
                    from_addr: Some("Alice <alice@example.com>".to_string()),
                    to_addrs: vec!["bob@example.com".to_string()],
                    cc_addrs: vec![],
                    received_at: Some("2026-12-20T10:00:00Z".to_string()),
                    read: false,
                    importance: 1,
                    message_class: Some("IPM.Note".to_string()),
                    body_text: body_text.map(str::to_string),
                    body_state: body_state.to_string(),
                    has_attachments: !attachments.is_empty(),
                    smime: smime.map(str::to_string),
                    attachments,
                    present: PresentFields::all(),
                },
            )
            .unwrap();
        if let Some((html, html_state)) = html {
            let message = store.get_message(id).unwrap().unwrap();
            let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
            let identity = MessageIdentity::new(folder.account_id, &message);
            assert!(store
                .update_message_html(&identity, html, html_state)
                .unwrap());
        }
        let message = store.get_message(id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        let identity = MessageIdentity::new(folder.account_id, &message);
        (message, identity)
    }

    fn inner_html_outcome(
        kind: SmimeKind,
        status: SmimeStatus,
        html: &str,
        authoritative: bool,
    ) -> SmimeOutcome {
        let mut inner = InnerMime::default();
        if authoritative {
            inner.html = Some(html.to_string());
        }
        SmimeOutcome {
            result: SmimeResult {
                kind,
                status,
                backend: None,
                signer: None,
                body_text: None,
                warning: None,
                error: None,
                body_authoritative: authoritative,
                inner: if authoritative { Some(inner) } else { None },
            },
            fetched: false,
        }
    }

    fn enveloped_der() -> Vec<u8> {
        vec![
            0x30, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x03, 0xa0,
            0x03, 0x02, 0x01, 0x00,
        ]
    }

    fn detached_der() -> Vec<u8> {
        vec![
            0x30, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x03, 0x02, 0x01, 0x00,
        ]
    }

    #[test]
    fn plain_body_text_nonempty_but_html_missing_fetches_html_type2() {
        let (_db, store, folder_id) = setup("plain-fetch-html");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:plain",
            Some("plain fallback"),
            "full",
            None,
            None,
            vec![],
        );
        let mock = MockP15::new();
        *mock.fetch.borrow_mut() = Box::new(|_, _, message, force| {
            assert!(!force);
            message.body_html = Some("<p>fetched <b>HTML</b></p>".to_string());
            message.html_state = "full".to_string();
            Ok(FetchOutcome {
                fetched: true,
                truncated: false,
                warning: None,
            })
        });
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert_eq!(mock.fetch_calls.borrow().as_slice(), &[false]);
        assert_eq!(content.body_html(), Some("<p>fetched <b>HTML</b></p>"));
        assert!(!content.authoritative_inner);
        assert!(
            content.warnings.is_empty(),
            "warnings={:?}",
            content.warnings
        );
    }

    #[test]
    fn plain_cached_full_html_does_not_fetch_even_if_fetch_flag_false() {
        let (_db, store, folder_id) = setup("plain-cached-full");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:cached",
            Some("plain"),
            "full",
            Some(("<p>cached HTML</p>", "full")),
            None,
            vec![],
        );
        let mock = MockP15::new();
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert_eq!(content.body_html(), Some("<p>cached HTML</p>"));
    }

    #[test]
    fn fetch_force_refreshes_even_when_html_full() {
        let (_db, store, folder_id) = setup("plain-force");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:force",
            Some("plain"),
            "full",
            Some(("<p>old HTML</p>", "full")),
            None,
            vec![],
        );
        let mock = MockP15::new();
        *mock.fetch.borrow_mut() = Box::new(|_, _, message, force| {
            assert!(force);
            message.body_html = Some("<p>new HTML</p>".to_string());
            Ok(FetchOutcome {
                fetched: true,
                truncated: false,
                warning: None,
            })
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert_eq!(mock.fetch_calls.borrow().as_slice(), &[true]);
        assert_eq!(content.body_html(), Some("<p>new HTML</p>"));
    }

    #[test]
    fn plain_fetch_truncated_sets_truncated_and_warning() {
        let (_db, store, folder_id) = setup("plain-truncated");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:trunc",
            Some("local plain"),
            "full",
            None,
            None,
            vec![],
        );
        let mock = MockP15::new();
        *mock.fetch.borrow_mut() = Box::new(|_, _, message, _| {
            message.body_html = Some("<p>partial</p>".to_string());
            message.html_state = "partial".to_string();
            Ok(FetchOutcome {
                fetched: true,
                truncated: true,
                warning: Some("fetched HTML body is truncated".to_string()),
            })
        });
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert!(content.truncated);
        assert_eq!(content.body_html(), Some("<p>partial</p>"));
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("truncated")));
    }

    #[test]
    fn plain_credential_failure_degrades_with_local_content_or_returns_auth_error() {
        let (_db, store, folder_id) = setup("plain-auth-degrade");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:local",
            Some("local body"),
            "full",
            None,
            None,
            vec![],
        );
        let mock = MockP15::new();
        *mock.fetch.borrow_mut() =
            Box::new(|_, _, _, _| Err(Error::Auth("no credentials".to_string())));
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert_eq!(content.body_text(), Some("local body"));
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("credentials")));
        assert!(mock.fetch_calls.borrow().as_slice() == [false]);

        // 没有本地正文/HTML/S/MIME 时，认证错误继续向上返回。
        let (message, identity2) = create_message(
            &store,
            folder_id,
            "1:empty",
            None,
            "missing",
            None,
            None,
            vec![],
        );
        assert!(message.body_html.is_none());
        let err = load_p15_content(&store, &identity2, false, &mock).unwrap_err();
        assert!(matches!(err, Error::Auth(_)), "err={err:?}");
    }

    #[test]
    fn encrypted_uses_authoritative_inner_and_never_fetches_or_falls_back_outer() {
        let (_db, store, folder_id) = setup("encrypted-inner");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:enc",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:enc:1", Some(10))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|kind, mode| {
            assert_eq!(kind, SmimeKind::Encrypted);
            assert_eq!(mode, SmimeLoadMode::LocalPreferred);
            Ok(SmimeBytes {
                bytes: Ok(b"p7m".to_vec()),
                fetched: false,
                from_local: true,
            })
        });
        *mock.decrypt.borrow_mut() = Box::new(|bytes, fetched| {
            assert_eq!(bytes, b"p7m");
            assert!(!fetched);
            inner_html_outcome(
                SmimeKind::Encrypted,
                SmimeStatus::Decrypted,
                "<p>inner html</p>",
                true,
            )
        });
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>inner html</p>"));
        assert!(!content.warnings.iter().any(|w| w.contains("outer")));
    }

    #[test]
    fn encrypted_force_refetch_uses_network_new_bytes_and_no_outer_type2() {
        let (_db, store, folder_id) = setup("encrypted-force-new");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:enc-force",
            Some("outer"),
            "full",
            Some(("<p>outer</p>", "full")),
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:enc-force:1", Some(10))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, mode| match mode {
            SmimeLoadMode::LocalOnly => Ok(SmimeBytes {
                bytes: Ok(b"old-p7m".to_vec()),
                fetched: false,
                from_local: true,
            }),
            SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                bytes: Ok(b"new-p7m".to_vec()),
                fetched: true,
                from_local: false,
            }),
            other => panic!("unexpected mode {other:?}"),
        });
        *mock.decrypt.borrow_mut() = Box::new(|bytes, fetched| {
            let html = if bytes == b"new-p7m" {
                assert!(fetched);
                "<p>new inner</p>"
            } else {
                assert!(!fetched);
                "<p>old inner</p>"
            };
            inner_html_outcome(SmimeKind::Encrypted, SmimeStatus::Decrypted, html, true)
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert_eq!(
            mock.load_calls.borrow().as_slice(),
            &[
                (SmimeKind::Encrypted, SmimeLoadMode::LocalOnly),
                (SmimeKind::Encrypted, SmimeLoadMode::NetworkOnly)
            ]
        );
        assert_eq!(content.body_html(), Some("<p>new inner</p>"));
    }

    #[test]
    fn encrypted_force_refetch_failure_falls_back_usable_old_result() {
        let (_db, store, folder_id) = setup("encrypted-force-old");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:enc-old",
            Some("outer"),
            "full",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:enc-old:1", Some(10))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, mode| match mode {
            SmimeLoadMode::LocalOnly => Ok(SmimeBytes {
                bytes: Ok(b"old-p7m".to_vec()),
                fetched: false,
                from_local: true,
            }),
            SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                bytes: Err(Error::Protocol("fetch failed".to_string())),
                fetched: true,
                from_local: false,
            }),
            other => panic!("unexpected mode {other:?}"),
        });
        *mock.decrypt.borrow_mut() = Box::new(|_, _| {
            inner_html_outcome(
                SmimeKind::Encrypted,
                SmimeStatus::Decrypted,
                "<p>old inner</p>",
                true,
            )
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert_eq!(content.body_html(), Some("<p>old inner</p>"));
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("previously cached")));
    }

    #[test]
    fn encrypted_force_failure_without_usable_old_never_falls_back_outer() {
        let (_db, store, folder_id) = setup("encrypted-force-fail");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:enc-fail",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:enc-fail:1", Some(10))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, mode| match mode {
            SmimeLoadMode::LocalOnly => Ok(SmimeBytes {
                bytes: Err(Error::Config("not cached".to_string())),
                fetched: false,
                from_local: false,
            }),
            SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                bytes: Err(Error::Protocol("fetch failed".to_string())),
                fetched: true,
                from_local: false,
            }),
            other => panic!("unexpected mode {other:?}"),
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), None);
        assert_eq!(content.body_text(), None);
        assert!(content.warnings.iter().any(|w| w.contains("refetch")));
    }

    #[test]
    fn opaque_signed_authoritative_inner_no_outer_and_force_refetch_bypasses_local() {
        let (_db, store, folder_id) = setup("signed-opaque");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:opaque",
            Some("outer"),
            "full",
            Some(("<p>outer</p>", "full")),
            Some("signed"),
            vec![attachment("smime.p7s", "1:opaque:1", Some(20))],
        );
        let old = enveloped_der();
        let new = detached_der(); // different bytes but verify mock controls result
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|kind, mode| {
            assert_eq!(kind, SmimeKind::Signed);
            match mode {
                SmimeLoadMode::LocalPreferred => Ok(SmimeBytes {
                    bytes: Ok(enveloped_der()),
                    fetched: false,
                    from_local: true,
                }),
                SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                    bytes: Ok(detached_der()),
                    fetched: true,
                    from_local: false,
                }),
                other => panic!("unexpected mode {other:?}"),
            }
        });
        *mock.verify.borrow_mut() = Box::new(move |_, bytes, fetched| {
            let html = if bytes == old.as_slice() {
                assert!(!fetched);
                "<p>old opaque</p>"
            } else {
                assert_eq!(bytes, new.as_slice());
                assert!(fetched);
                "<p>new opaque</p>"
            };
            inner_html_outcome(SmimeKind::Signed, SmimeStatus::Verified, html, true)
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert_eq!(
            mock.load_calls.borrow().as_slice(),
            &[
                (SmimeKind::Signed, SmimeLoadMode::LocalPreferred),
                (SmimeKind::Signed, SmimeLoadMode::NetworkOnly)
            ]
        );
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>new opaque</p>"));
    }

    #[test]
    fn opaque_signed_force_failure_falls_back_old_and_never_outer() {
        let (_db, store, folder_id) = setup("signed-opaque-fail");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:opaque-fail",
            Some("outer"),
            "full",
            Some(("<p>outer</p>", "full")),
            Some("signed"),
            vec![attachment("smime.p7s", "1:opaque-fail:1", Some(20))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, mode| match mode {
            SmimeLoadMode::LocalPreferred => Ok(SmimeBytes {
                bytes: Ok(enveloped_der()),
                fetched: false,
                from_local: true,
            }),
            SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                bytes: Err(Error::Protocol("fetch failed".to_string())),
                fetched: true,
                from_local: false,
            }),
            other => panic!("unexpected mode {other:?}"),
        });
        *mock.verify.borrow_mut() = Box::new(|_, _, _| {
            inner_html_outcome(
                SmimeKind::Signed,
                SmimeStatus::Verified,
                "<p>old opaque</p>",
                true,
            )
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>old opaque</p>"));
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("previously cached")));
    }

    #[test]
    fn detached_signed_fetches_outer_html_and_reverifies_with_updated_outer_body() {
        let (_db, store, folder_id) = setup("signed-detached");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:detached",
            Some("old outer text"),
            "full",
            None,
            Some("signed"),
            vec![attachment("smime.p7s", "1:detached:1", Some(20))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, mode| {
            assert_eq!(mode, SmimeLoadMode::LocalPreferred);
            Ok(SmimeBytes {
                bytes: Ok(detached_der()),
                fetched: false,
                from_local: true,
            })
        });
        *mock.fetch.borrow_mut() = Box::new(|_, _, message, force| {
            assert!(!force);
            message.body_html = Some("<p>outer fetched HTML</p>".to_string());
            message.html_state = "full".to_string();
            message.body_text = Some("updated outer text".to_string());
            Ok(FetchOutcome {
                fetched: true,
                truncated: false,
                warning: None,
            })
        });
        *mock.verify.borrow_mut() = Box::new(|message, bytes, fetched| {
            assert_eq!(bytes, detached_der());
            assert!(!fetched);
            assert_eq!(message.body_text.as_deref(), Some("updated outer text"));
            let mut outcome = SmimeOutcome {
                result: SmimeResult {
                    kind: SmimeKind::Signed,
                    status: SmimeStatus::Verified,
                    backend: None,
                    signer: None,
                    body_text: message.body_text.clone(),
                    warning: None,
                    error: None,
                    body_authoritative: false,
                    inner: None,
                },
                fetched,
            };
            outcome.result.signer = None;
            outcome
        });
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert_eq!(mock.fetch_calls.borrow().as_slice(), &[false]);
        assert!(!content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>outer fetched HTML</p>"));
        assert_eq!(
            content.smime.as_ref().unwrap().status,
            SmimeStatus::Verified
        );
        // 顶层 detached 不会触发签名附件的网络重取（本地优先即用）。
        assert_eq!(
            mock.load_calls.borrow().as_slice(),
            &[(SmimeKind::Signed, SmimeLoadMode::LocalPreferred)]
        );
    }

    #[test]
    fn detached_signed_force_refreshes_outer_html_and_reverifies() {
        let (_db, store, folder_id) = setup("signed-detached-force");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:detached-force",
            Some("old outer"),
            "full",
            Some(("<p>old outer html</p>", "full")),
            Some("signed"),
            vec![attachment("smime.p7s", "1:detached-force:1", Some(20))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, _| {
            Ok(SmimeBytes {
                bytes: Ok(detached_der()),
                fetched: false,
                from_local: true,
            })
        });
        *mock.fetch.borrow_mut() = Box::new(|_, _, message, force| {
            assert!(force);
            message.body_html = Some("<p>refetched outer html</p>".to_string());
            Ok(FetchOutcome {
                fetched: true,
                truncated: false,
                warning: None,
            })
        });
        let verify_calls = std::rc::Rc::new(RefCell::new(0usize));
        let verify_calls_clone = verify_calls.clone();
        *mock.verify.borrow_mut() = Box::new(move |message, _, fetched| {
            *verify_calls_clone.borrow_mut() += 1;
            assert_eq!(
                message.body_html.as_deref(),
                Some("<p>refetched outer html</p>")
            );
            SmimeOutcome {
                result: SmimeResult {
                    kind: SmimeKind::Signed,
                    status: SmimeStatus::VerificationFailed,
                    backend: None,
                    signer: None,
                    body_text: None,
                    warning: None,
                    error: Some("signature verification failed".to_string()),
                    body_authoritative: false,
                    inner: None,
                },
                fetched,
            }
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert_eq!(mock.fetch_calls.borrow().as_slice(), &[true]);
        assert_eq!(*verify_calls.borrow(), 1);
        assert!(!content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>refetched outer html</p>"));
        assert_eq!(
            content.smime.as_ref().unwrap().status,
            SmimeStatus::VerificationFailed
        );
        // verification_failed 不影响外层正文展示，但记入 warnings。
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("verification")));
    }

    #[test]
    fn signed_missing_attachment_and_load_error_show_outer_body_with_smime_error() {
        let (_db, store, folder_id) = setup("signed-missing");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:missing",
            Some("outer"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("signed"),
            vec![],
        );
        let mock = MockP15::new();
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert!(!content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>outer html</p>"));
        assert!(content.smime.as_ref().unwrap().error.is_some());
        assert!(mock.load_calls.borrow().is_empty());

        let (_message2, identity2) = create_message(
            &store,
            folder_id,
            "1:loaderr",
            Some("outer2"),
            "full",
            None,
            Some("signed"),
            vec![attachment("smime.p7s", "1:loaderr:1", Some(20))],
        );
        let mock2 = MockP15::new();
        *mock2.load.borrow_mut() = Box::new(|_, _| {
            Ok(SmimeBytes {
                bytes: Err(Error::Protocol("attachment fetch failed".to_string())),
                fetched: true,
                from_local: false,
            })
        });
        let content2 = load_p15_content(&store, &identity2, false, &mock2).unwrap();
        assert_eq!(content2.body_text(), Some("outer2"));
        assert!(content2
            .smime
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or("")
            .contains("attachment fetch failed"));
    }
}
