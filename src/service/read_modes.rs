//! P15 读信模式（默认 human / `--agent` / `--open`）共享的数据流编排
//! （DESIGN.md §6.1.1 / §6.1.6）。
//!
//! 策略摘要：
//! - 非 S/MIME 与顶层 detached 签名：以 HTML 为目标载体，`body_html` 缺失/仅空白或
//!   `html_state != full`（或 `--fetch`）就 Fetch 外层 Type=2；错误降级 warning，
//!   本地无可用内容时认证错误继续向上返回。
//! - 顶层加密 / top-level opaque signedData / 内层 signed：按 CMS 结构判定为权威内层，
//!   绝不 Fetch 外层 Type=2，也绝不回退外层缓存正文；`--fetch` 绕过本地附件缓存重取。
//! - 顶层 detached 签名：外层正文 + 外层候选正文验签；`--fetch` 强制刷新外层后重新验签。

use crate::error::{Error, Result};
use crate::render::{self, ReadContent, ReadContentInput};
use crate::service::read::{self, FetchOutcome};
use crate::service::smime::{self as smime_service, SmimeBytes, SmimeLoadMode, SmimeOutcome};
use crate::smime::{self, SmimeKind, SmimeResult};
use crate::store::{
    is_non_whitespace_html, MessageIdentity, Store, StoredMessage, BODY_STATE_PARTIAL,
};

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
        .is_some_and(is_non_whitespace_html);
    let local_smime =
        kind.is_some_and(|kind| smime_service::has_local_smime_candidate(message, kind));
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
        .is_some_and(is_non_whitespace_html);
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
    let hint = smime::detect_smime(&current);
    let mut warnings: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut authoritative_inner = false;
    let mut smime_result: Option<SmimeResult> = None;

    if let Some(hint_kind) = hint {
        if find_p15_candidate(&current, hint_kind).is_none() {
            if hint_kind == SmimeKind::Encrypted {
                authoritative_inner = true;
                let outcome = smime_service::missing_attachment_outcome(
                    SmimeKind::Encrypted,
                    &current,
                    false,
                );
                smime_result = Some(outcome.result);
            } else {
                let outcome =
                    smime_service::missing_attachment_outcome(SmimeKind::Signed, &current, false);
                let fetch = fetch_outer_with_degrade(
                    services,
                    store,
                    expected,
                    &mut current,
                    force_fetch,
                    hint,
                )?;
                push_warning(&mut warnings, fetch.warning.clone());
                truncated = outer_truncated(&current, fetch.truncated);
                smime_result = Some(outcome.result);
            }
        } else {
            let initial_mode = if force_fetch && hint_kind == SmimeKind::Encrypted {
                SmimeLoadMode::LocalOnly
            } else {
                SmimeLoadMode::LocalPreferred
            };
            let mut initial_step = load_smime_or_degrade(
                services,
                store,
                expected,
                &current,
                hint_kind,
                initial_mode,
            )?;
            // 加密提示 + --fetch：LocalOnly 没有本地候选字节时，先网络取回候选再按 CMS 分类。
            if force_fetch && hint_kind == SmimeKind::Encrypted {
                let need_network = matches!(
                    &initial_step,
                    LoadSmimeStep::Loaded(loaded)
                        if loaded.bytes.is_err() && !loaded.from_local
                );
                if need_network {
                    initial_step = load_smime_or_degrade(
                        services,
                        store,
                        expected,
                        &current,
                        hint_kind,
                        SmimeLoadMode::NetworkOnly,
                    )?;
                }
            }

            match initial_step {
                LoadSmimeStep::Degraded(outcome) => {
                    if hint_kind == SmimeKind::Encrypted {
                        authoritative_inner = true;
                    }
                    smime_result = Some(outcome.result);
                }
                LoadSmimeStep::Loaded(loaded) => {
                    let initial_fetched = loaded.fetched;
                    let initial_from_local = loaded.from_local;
                    match loaded.bytes {
                        Ok(mut bytes) => {
                            let mut fetched = initial_fetched;
                            let mut from_local = initial_from_local;
                            let mut payload_kind = smime::classify_top_level_pkcs7_payload(
                                &bytes,
                                smime::MAX_MIME_TOTAL_BYTES,
                            );
                            // --fetch 且本地缓存分类为 Invalid：先绕过本地缓存重取并重新分类；
                            // 只有重取失败或重取后仍无效才进入 fail-closed。非 --fetch 保持原行为。
                            let initial_invalid = if force_fetch && from_local {
                                match &payload_kind {
                                    smime::Pkcs7PayloadKind::Invalid(message) => {
                                        Some(message.clone())
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            };
                            if let Some(initial_message) = initial_invalid {
                                match load_smime_or_degrade(
                                    services,
                                    store,
                                    expected,
                                    &current,
                                    hint_kind,
                                    SmimeLoadMode::NetworkOnly,
                                )? {
                                    LoadSmimeStep::Degraded(outcome) => {
                                        let detail = format!(
                                            "{initial_message}; failed to refetch S/MIME attachment for message {}: {}",
                                            current.server_id,
                                            outcome.result.error.as_deref().unwrap_or(
                                                "failed to resolve credentials or fetch attachment"
                                            )
                                        );
                                        payload_kind = smime::Pkcs7PayloadKind::Invalid(detail);
                                    }
                                    LoadSmimeStep::Loaded(refetched) => {
                                        fetched = refetched.fetched;
                                        from_local = refetched.from_local;
                                        match refetched.bytes {
                                            Ok(new_bytes) => {
                                                bytes = new_bytes;
                                                payload_kind =
                                                    smime::classify_top_level_pkcs7_payload(
                                                        &bytes,
                                                        smime::MAX_MIME_TOTAL_BYTES,
                                                    );
                                            }
                                            Err(err) => {
                                                payload_kind =
                                                    smime::Pkcs7PayloadKind::Invalid(format!(
                                                        "{initial_message}; failed to refetch S/MIME attachment for message {}: {err}",
                                                        current.server_id
                                                    ));
                                            }
                                        }
                                    }
                                }
                            }
                            match payload_kind {
                                smime::Pkcs7PayloadKind::Enveloped => {
                                    authoritative_inner = true;
                                    let outcome = decrypt_authoritative_p15(
                                        services,
                                        store,
                                        expected,
                                        &current,
                                        hint_kind,
                                        &bytes,
                                        fetched,
                                        from_local,
                                        force_fetch,
                                    )?;
                                    smime_result = Some(outcome.result);
                                }
                                smime::Pkcs7PayloadKind::Opaque(_)
                                | smime::Pkcs7PayloadKind::Oversized => {
                                    authoritative_inner = true;
                                    let outcome = verify_authoritative_p15(
                                        services,
                                        store,
                                        expected,
                                        &current,
                                        hint_kind,
                                        &bytes,
                                        fetched,
                                        from_local,
                                        force_fetch,
                                    )?;
                                    smime_result = Some(outcome.result);
                                }
                                smime::Pkcs7PayloadKind::Detached(_) => {
                                    let outcome = detached_outcome_p15(
                                        services,
                                        store,
                                        expected,
                                        &mut current,
                                        hint_kind,
                                        &bytes,
                                        fetched,
                                        force_fetch,
                                        &mut warnings,
                                        &mut truncated,
                                    )?;
                                    smime_result = Some(outcome.result);
                                }
                                smime::Pkcs7PayloadKind::Invalid(message) => {
                                    // 结构无效/未知 CMS：fail-closed，不 Fetch Type=2、
                                    // 不展示外层正文，也不走 detached 验签或解密路径。
                                    authoritative_inner = true;
                                    let kind_label = match hint_kind {
                                        SmimeKind::Encrypted => "encrypted",
                                        SmimeKind::Signed => "signed",
                                    };
                                    let mut result = services.smime_error_result(
                                        hint_kind,
                                        &current,
                                        &format!(
                                            "invalid S/MIME {kind_label} attachment structure: {message}"
                                        ),
                                    );
                                    result.body_text = None;
                                    result.body_authoritative = true;
                                    result.inner = Some(crate::smime::InnerMime::default());
                                    smime_result = Some(result);
                                }
                            }
                        }
                        Err(err) => {
                            if hint_kind == SmimeKind::Encrypted {
                                authoritative_inner = true;
                                let error = if force_fetch {
                                    format!(
                                        "failed to refetch S/MIME attachment for message {}: {err}",
                                        current.server_id
                                    )
                                } else {
                                    err.to_string()
                                };
                                let result = services.smime_error_result(
                                    SmimeKind::Encrypted,
                                    &current,
                                    &error,
                                );
                                smime_result = Some(result);
                            } else {
                                let fetch = fetch_outer_with_degrade(
                                    services,
                                    store,
                                    expected,
                                    &mut current,
                                    force_fetch,
                                    hint,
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
                }
            }
        }
    } else {
        let fetch =
            fetch_outer_with_degrade(services, store, expected, &mut current, force_fetch, hint)?;
        push_warning(&mut warnings, fetch.warning.clone());
        truncated = outer_truncated(&current, fetch.truncated);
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

fn find_p15_candidate(
    message: &StoredMessage,
    hint: SmimeKind,
) -> Option<&crate::store::StoredAttachment> {
    smime::find_smime_attachment(message, hint)
        .or_else(|| smime::find_any_smime_attachment(message))
}

enum LoadSmimeStep {
    Loaded(SmimeBytes),
    Degraded(Box<SmimeOutcome>),
}

/// 加载 S/MIME 附件字节；认证错误在本地仍有可用内容时降级为 warning，否则保留 Auth 类别上抛。
fn load_smime_or_degrade(
    services: &dyn P15Services,
    store: &Store,
    expected: &MessageIdentity,
    message: &StoredMessage,
    kind: SmimeKind,
    mode: SmimeLoadMode,
) -> Result<LoadSmimeStep> {
    match services.load_smime_bytes(store, expected, message, kind, mode) {
        Ok(loaded) => Ok(LoadSmimeStep::Loaded(loaded)),
        Err(Error::Auth(err)) => {
            if local_content_available(message, Some(kind)) {
                let error = format!(
                    "failed to resolve credentials while loading S/MIME attachment for message {}: authentication failed: {err}; showing locally cached content",
                    message.server_id
                );
                let result = services.smime_error_result(kind, message, &error);
                Ok(LoadSmimeStep::Degraded(Box::new(SmimeOutcome {
                    result,
                    fetched: false,
                })))
            } else {
                Err(Error::Auth(err))
            }
        }
        Err(err) => Err(err),
    }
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

/// 权威加密/内层解密：`--fetch` 且初始字节来自本地时先算旧结果，再网络重取并回退。
#[allow(clippy::too_many_arguments)]
fn decrypt_authoritative_p15(
    services: &dyn P15Services,
    store: &Store,
    expected: &MessageIdentity,
    message: &StoredMessage,
    hint: SmimeKind,
    initial_bytes: &[u8],
    initial_fetched: bool,
    initial_from_local: bool,
    force_fetch: bool,
) -> Result<SmimeOutcome> {
    if !force_fetch || !initial_from_local {
        return Ok(services.decrypt_encrypted(initial_bytes, initial_fetched));
    }
    // --fetch：先基于本地旧附件得到旧结果，用于网络重取/解密失败时的可用结果回退。
    let old_outcome = services.decrypt_encrypted(initial_bytes, false);
    let old_usable = smime_service::smime_result_usable(&old_outcome.result).then_some(old_outcome);

    let loaded = match load_smime_or_degrade(
        services,
        store,
        expected,
        message,
        hint,
        SmimeLoadMode::NetworkOnly,
    )? {
        LoadSmimeStep::Degraded(outcome) => {
            if let Some(old) = old_usable {
                return Ok(smime_service::with_result_warning(
                    old,
                    &format!(
                        "failed to resolve credentials while refetching S/MIME attachment for message {}; using previously cached S/MIME result",
                        message.server_id
                    ),
                ));
            }
            return Ok(*outcome);
        }
        LoadSmimeStep::Loaded(loaded) => loaded,
    };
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

/// 权威署名校验：`--fetch` 且初始字节来自本地时先算旧结果，再网络重取并回退。
#[allow(clippy::too_many_arguments)]
fn verify_authoritative_p15(
    services: &dyn P15Services,
    store: &Store,
    expected: &MessageIdentity,
    message: &StoredMessage,
    hint: SmimeKind,
    initial_bytes: &[u8],
    initial_fetched: bool,
    initial_from_local: bool,
    force_fetch: bool,
) -> Result<SmimeOutcome> {
    if !force_fetch || !initial_from_local {
        return Ok(services.verify_signed(message, initial_bytes, initial_fetched));
    }
    let old_outcome = services.verify_signed(message, initial_bytes, false);
    let old_usable = smime_service::smime_result_usable(&old_outcome.result).then_some(old_outcome);

    let loaded = match load_smime_or_degrade(
        services,
        store,
        expected,
        message,
        hint,
        SmimeLoadMode::NetworkOnly,
    )? {
        LoadSmimeStep::Degraded(outcome) => {
            if let Some(old) = old_usable {
                return Ok(smime_service::with_result_warning(
                    old,
                    &format!(
                        "failed to resolve credentials while refetching S/MIME attachment for message {}; using previously cached S/MIME result",
                        message.server_id
                    ),
                ));
            }
            return Ok(*outcome);
        }
        LoadSmimeStep::Loaded(loaded) => loaded,
    };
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

/// 顶层 detached 签名：外层正文（`--fetch` 刷新后）参与验签。
#[allow(clippy::too_many_arguments)]
fn detached_outcome_p15(
    services: &dyn P15Services,
    store: &Store,
    expected: &MessageIdentity,
    current: &mut StoredMessage,
    hint: SmimeKind,
    bytes: &[u8],
    fetched: bool,
    force_fetch: bool,
    warnings: &mut Vec<String>,
    truncated: &mut bool,
) -> Result<SmimeOutcome> {
    let fetch =
        fetch_outer_with_degrade(services, store, expected, current, force_fetch, Some(hint))?;
    push_warning(warnings, fetch.warning.clone());
    *truncated = outer_truncated(current, fetch.truncated);
    Ok(services.verify_signed(current, bytes, fetched))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SmimeConfig;
    use crate::eas::models::{Folder, PresentFields};
    use crate::error::{Error, Result};
    use crate::service::smime::{SmimeBytes, SmimeLoadMode, SmimeOutcome};
    use crate::smime::{
        CommandOutput, CommandRunner, InnerMime, SmimeKind, SmimeResult, SmimeStatus,
    };
    use crate::store::{HtmlUpdateOutcome, NewAttachment, NewMessage};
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
            assert_eq!(
                store
                    .update_message_html(&identity, html, html_state)
                    .unwrap(),
                HtmlUpdateOutcome::Updated
            );
        }
        let message = store.get_message(id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        let identity = MessageIdentity::new(folder.account_id, &message);
        (message, identity)
    }

    fn mark_attachment_local(store: &Store, message_id: i64, local_path: &str) {
        let message = store.get_message(message_id).unwrap().unwrap();
        let folder = store.folder_by_id(message.folder_id).unwrap().unwrap();
        let identity = MessageIdentity::new(folder.account_id, &message);
        let attachment = &message.attachments[0];
        assert!(store
            .update_attachment_local_path(
                &identity,
                attachment.id,
                &attachment.file_reference,
                local_path,
            )
            .unwrap());
    }

    struct HtmlCandidateRunner {
        expected: Vec<u8>,
        checked: std::rc::Rc<RefCell<Vec<Vec<u8>>>>,
    }

    impl CommandRunner for HtmlCandidateRunner {
        fn run(
            &self,
            _program: &str,
            args: &[String],
            _env: &[(String, String)],
            _stdin: Option<&[u8]>,
            _timeout: std::time::Duration,
        ) -> Result<CommandOutput> {
            let content = args
                .iter()
                .position(|arg| arg == "-content")
                .and_then(|index| args.get(index + 1))
                .and_then(|path| fs::read(path).ok());
            let Some(content) = content else {
                return Ok(CommandOutput {
                    status: Some(1),
                    success: false,
                    stdout: Vec::new(),
                    stderr: b"missing content argument".to_vec(),
                });
            };
            self.checked.borrow_mut().push(content.clone());
            let success = content == self.expected;
            Ok(CommandOutput {
                status: Some(if success { 0 } else { 1 }),
                success,
                stdout: Vec::new(),
                stderr: if success {
                    Vec::new()
                } else {
                    b"content mismatch".to_vec()
                },
            })
        }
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
        enveloped_der_with_version(0)
    }

    fn enveloped_der_with_version(version: u8) -> Vec<u8> {
        vec![
            0x30, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x03, 0xa0,
            0x03, 0x02, 0x01, version,
        ]
    }

    fn detached_der() -> Vec<u8> {
        vec![
            0x30, 0x23, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x16, 0x30, 0x14, 0x02, 0x01, 0x01, 0x31, 0x00, 0x30, 0x0b, 0x06, 0x09, 0x2a, 0x86,
            0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01, 0x31, 0x00,
        ]
    }

    fn opaque_signed_der() -> Vec<u8> {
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
        let econtent = der_node(0xa0, &der_node(0x04, b"inner"));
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
    fn plain_full_whitespace_html_triggers_fetch() {
        let (_db, store, folder_id) = setup("plain-ws-fetch");
        let (message, identity) = create_message(
            &store,
            folder_id,
            "1:ws-fetch",
            Some("local plain"),
            "full",
            None,
            None,
            vec![],
        );
        store
            .execute_batch_for_test(&format!(
                "UPDATE message SET body_html = '   ', html_state = 'full' WHERE id = {};",
                message.id
            ))
            .unwrap();
        let mock = MockP15::new();
        *mock.fetch.borrow_mut() = Box::new(|_, _, message, force| {
            assert!(!force);
            message.body_html = Some("<p>fetched fresh html</p>".to_string());
            message.html_state = "full".to_string();
            Ok(FetchOutcome {
                fetched: true,
                truncated: false,
                warning: None,
            })
        });
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert_eq!(mock.fetch_calls.borrow().as_slice(), &[false]);
        assert_eq!(content.body_html(), Some("<p>fetched fresh html</p>"));
        assert!(
            content.warnings.is_empty(),
            "warnings={:?}",
            content.warnings
        );
    }

    #[test]
    fn plain_whitespace_only_html_auth_failure_returns_auth_error() {
        for (case, html_state) in [("partial", "partial"), ("full", "full")] {
            let (_db, store, folder_id) = setup(&format!("plain-ws-auth-{case}"));
            let (message, identity) = create_message(
                &store,
                folder_id,
                &format!("1:ws-auth-{case}"),
                None,
                "missing",
                None,
                None,
                vec![],
            );
            store
                .execute_batch_for_test(&format!(
                    "UPDATE message SET body_html = '   ', html_state = '{html_state}' WHERE id = {};",
                    message.id
                ))
                .unwrap();
            let mock = MockP15::new();
            *mock.fetch.borrow_mut() =
                Box::new(|_, _, _, _| Err(Error::Auth("no credentials".to_string())));
            let err = load_p15_content(&store, &identity, false, &mock).unwrap_err();
            assert!(matches!(err, Error::Auth(_)), "case={case} err={err:?}");
            assert_eq!(
                mock.fetch_calls.borrow().as_slice(),
                &[false],
                "case={case}"
            );
        }
    }

    #[test]
    fn outer_truncated_ignores_whitespace_html() {
        let (_db, store, folder_id) = setup("plain-ws-trunc");
        let (message, _identity) = create_message(
            &store,
            folder_id,
            "1:ws-trunc",
            Some("local plain"),
            "partial",
            None,
            None,
            vec![],
        );
        store
            .execute_batch_for_test(&format!(
                "UPDATE message SET body_html = '   ', html_state = 'full' WHERE id = {};",
                message.id
            ))
            .unwrap();
        let current = store.get_message(message.id).unwrap().unwrap();
        assert!(outer_truncated(&current, false));
        assert!(outer_truncated(&current, true));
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
    fn invalid_smime_payloads_fail_closed_without_fetch_or_outer_body() {
        use base64::Engine;
        let old_minimal = vec![
            0x30u8, 0x10, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02, 0xa0,
            0x03, 0x02, 0x01, 0x00,
        ];
        let data_oid = vec![
            0x30u8, 0x0b, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01,
        ];
        let forged_mime = |payload: &[u8]| {
            let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
            format!(
                "Content-Type: application/pkcs7-mime; smime-type=signed-data; name=\"smime.p7s\"\r\n\
Content-Transfer-Encoding: base64\r\n\r\n{encoded}\r\n"
            )
            .into_bytes()
        };
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("malformed_der", b"\x30\x82\x01\x00fake-der".to_vec()),
            ("empty", Vec::new()),
            ("older_minimal_signed", old_minimal),
            (
                "forged_mime_signed_data_garbage",
                forged_mime(b"not a CMS payload"),
            ),
            ("forged_mime_signed_data_oid", forged_mime(&data_oid)),
        ];
        for (hint_kind, hint, filename) in [
            (SmimeKind::Signed, "signed", "smime.p7s"),
            (SmimeKind::Encrypted, "encrypted", "smime.p7m"),
        ] {
            let kind_label = hint;
            for (name, payload) in &cases {
                let (_db, store, folder_id) = setup(&format!("invalid-{hint}-{name}"));
                let (_message, identity) = create_message(
                    &store,
                    folder_id,
                    "1:invalid-smime",
                    Some("outer plain"),
                    "full",
                    Some(("<p>outer html</p>", "full")),
                    Some(hint),
                    vec![attachment(filename, "1:invalid-smime:1", Some(10))],
                );
                let mock = MockP15::new();
                let bytes = payload.clone();
                *mock.load.borrow_mut() = Box::new(move |kind, mode| {
                    assert_eq!(kind, hint_kind);
                    assert_eq!(mode, SmimeLoadMode::LocalPreferred);
                    Ok(SmimeBytes {
                        bytes: Ok(bytes.clone()),
                        fetched: false,
                        from_local: true,
                    })
                });
                *mock.fetch.borrow_mut() = Box::new(|_, _, _, _| {
                    panic!("invalid S/MIME payload must not fetch outer body")
                });
                *mock.decrypt.borrow_mut() =
                    Box::new(|_, _| panic!("invalid S/MIME payload must not decrypt"));
                *mock.verify.borrow_mut() =
                    Box::new(|_, _, _| panic!("invalid S/MIME payload must not verify"));
                let content = load_p15_content(&store, &identity, false, &mock).unwrap();
                assert!(
                    mock.fetch_calls.borrow().is_empty(),
                    "case={name} hint={hint}"
                );
                assert_eq!(
                    mock.load_calls.borrow().as_slice(),
                    &[(hint_kind, SmimeLoadMode::LocalPreferred)],
                    "case={name} hint={hint}"
                );
                assert!(content.authoritative_inner, "case={name} hint={hint}");
                assert_eq!(content.body_html(), None, "case={name} hint={hint}");
                assert_eq!(content.body_text(), None, "case={name} hint={hint}");
                let result = content.smime.as_ref().expect("smime result");
                assert_eq!(result.kind, hint_kind, "case={name} hint={hint}");
                assert_eq!(
                    result.status,
                    SmimeStatus::Unverified,
                    "case={name} hint={hint}"
                );
                assert!(result.body_authoritative, "case={name} hint={hint}");
                assert!(result.body_text.is_none(), "case={name} hint={hint}");
                assert!(result.inner.is_some(), "case={name} hint={hint}");
                let expected_error = format!("invalid S/MIME {kind_label} attachment structure");
                let error = result.error.as_deref().unwrap_or("");
                assert!(
                    error.contains(&expected_error),
                    "case={name} hint={hint} error={error}"
                );
                assert!(
                    content
                        .warnings
                        .iter()
                        .any(|warning| warning.contains(&expected_error)),
                    "case={name} hint={hint} warnings={:?}",
                    content.warnings
                );
            }
        }
    }

    #[test]
    fn force_fetch_refetches_corrupt_local_smime_and_processes_valid_server_payload() {
        let corrupt = b"\x30\x82\x01\x00fake-der".to_vec();

        // 加密提示：本地 LocalOnly 损坏 → NetworkOnly 重取到有效 enveloped → 直接解密。
        let (_db, store, folder_id) = setup("corrupt-local-encrypted-refetch");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:corrupt-enc",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:corrupt-enc:1", Some(10))],
        );
        let mock = MockP15::new();
        let valid_enc = enveloped_der();
        let local_corrupt = corrupt.clone();
        let network_valid = valid_enc.clone();
        *mock.load.borrow_mut() = Box::new(move |kind, mode| {
            assert_eq!(kind, SmimeKind::Encrypted);
            match mode {
                SmimeLoadMode::LocalOnly => Ok(SmimeBytes {
                    bytes: Ok(local_corrupt.clone()),
                    fetched: false,
                    from_local: true,
                }),
                SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                    bytes: Ok(network_valid.clone()),
                    fetched: true,
                    from_local: false,
                }),
                other => panic!("unexpected load mode {other:?}"),
            }
        });
        *mock.decrypt.borrow_mut() = Box::new(move |bytes, fetched| {
            assert_eq!(bytes, valid_enc.as_slice());
            assert!(fetched);
            inner_html_outcome(
                SmimeKind::Encrypted,
                SmimeStatus::Decrypted,
                "<p>valid server inner</p>",
                true,
            )
        });
        *mock.fetch.borrow_mut() =
            Box::new(|_, _, _, _| panic!("authoritative encrypted must not fetch outer Type=2"));
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert_eq!(
            mock.load_calls.borrow().as_slice(),
            &[
                (SmimeKind::Encrypted, SmimeLoadMode::LocalOnly),
                (SmimeKind::Encrypted, SmimeLoadMode::NetworkOnly)
            ]
        );
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>valid server inner</p>"));
        assert!(content.smime.as_ref().unwrap().error.as_deref().is_none());

        // 签名提示：本地 LocalPreferred 损坏 → NetworkOnly 重取到有效 opaque → 验签。
        let (_db, store, folder_id) = setup("corrupt-local-signed-refetch");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:corrupt-signed",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("signed"),
            vec![attachment("smime.p7s", "1:corrupt-signed:1", Some(10))],
        );
        let mock = MockP15::new();
        let valid_signed = opaque_signed_der();
        let local_corrupt = corrupt.clone();
        let network_valid = valid_signed.clone();
        *mock.load.borrow_mut() = Box::new(move |kind, mode| {
            assert_eq!(kind, SmimeKind::Signed);
            match mode {
                SmimeLoadMode::LocalPreferred => Ok(SmimeBytes {
                    bytes: Ok(local_corrupt.clone()),
                    fetched: false,
                    from_local: true,
                }),
                SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                    bytes: Ok(network_valid.clone()),
                    fetched: true,
                    from_local: false,
                }),
                other => panic!("unexpected load mode {other:?}"),
            }
        });
        *mock.verify.borrow_mut() = Box::new(move |_, bytes, fetched| {
            assert_eq!(bytes, valid_signed.as_slice());
            assert!(fetched);
            inner_html_outcome(
                SmimeKind::Signed,
                SmimeStatus::Verified,
                "<p>valid server opaque</p>",
                true,
            )
        });
        *mock.fetch.borrow_mut() =
            Box::new(|_, _, _, _| panic!("authoritative signed must not fetch outer Type=2"));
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
        assert_eq!(content.body_html(), Some("<p>valid server opaque</p>"));
        assert!(content.smime.as_ref().unwrap().error.as_deref().is_none());
    }

    #[test]
    fn force_fetch_refetch_failure_or_still_invalid_fails_closed_without_outer() {
        let corrupt = b"\x30\x82\x01\x00fake-der".to_vec();

        // 重取失败：fail-closed，不展示本地损坏结果或外层正文。
        let (_db, store, folder_id) = setup("corrupt-refetch-fail");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:refetch-fail",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:refetch-fail:1", Some(10))],
        );
        let mock = MockP15::new();
        let local_corrupt = corrupt.clone();
        *mock.load.borrow_mut() = Box::new(move |_, mode| match mode {
            SmimeLoadMode::LocalOnly => Ok(SmimeBytes {
                bytes: Ok(local_corrupt.clone()),
                fetched: false,
                from_local: true,
            }),
            SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                bytes: Err(Error::Protocol("fetch failed".to_string())),
                fetched: true,
                from_local: false,
            }),
            other => panic!("unexpected load mode {other:?}"),
        });
        *mock.fetch.borrow_mut() = Box::new(|_, _, _, _| {
            panic!("refetch failure must remain fail-closed without outer Type=2")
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
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), None);
        assert_eq!(content.body_text(), None);
        let error = content
            .smime
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or("");
        assert!(error.contains("failed to refetch"), "error={error}");

        // 重取后仍无效：同样 fail-closed，不降级为外层正文或验签。
        let (_db, store, folder_id) = setup("corrupt-refetch-invalid");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:refetch-invalid",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("signed"),
            vec![attachment("smime.p7s", "1:refetch-invalid:1", Some(10))],
        );
        let mock = MockP15::new();
        let local_corrupt = corrupt.clone();
        let network_corrupt = corrupt.clone();
        *mock.load.borrow_mut() = Box::new(move |_, mode| match mode {
            SmimeLoadMode::LocalPreferred => Ok(SmimeBytes {
                bytes: Ok(local_corrupt.clone()),
                fetched: false,
                from_local: true,
            }),
            SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                bytes: Ok(network_corrupt.clone()),
                fetched: true,
                from_local: false,
            }),
            other => panic!("unexpected load mode {other:?}"),
        });
        *mock.fetch.borrow_mut() = Box::new(|_, _, _, _| {
            panic!("still-invalid refetch must remain fail-closed without outer Type=2")
        });
        *mock.verify.borrow_mut() =
            Box::new(|_, _, _| panic!("still-invalid refetch must not verify"));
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
        assert_eq!(content.body_html(), None);
        assert_eq!(content.body_text(), None);
        let error = content
            .smime
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or("");
        assert!(
            error.contains("invalid S/MIME signed attachment structure"),
            "error={error}"
        );
    }

    #[test]
    fn detached_p7m_hint_encrypted_missing_or_whitespace_html_fetches_type2() {
        for (case, whitespace_html) in [("missing", None), ("whitespace", Some("   "))] {
            let (_db, store, folder_id) = setup(&format!("detached-hint-enc-{case}"));
            let (message, identity) = create_message(
                &store,
                folder_id,
                &format!("1:detached-{case}"),
                Some("outer plain"),
                "full",
                None,
                Some("encrypted"),
                vec![attachment("smime.p7m", "1:detached:1", Some(20))],
            );
            if let Some(whitespace) = whitespace_html {
                store
                    .execute_batch_for_test(&format!(
                        "UPDATE message SET body_html = '{}', html_state = 'full' WHERE id = {};",
                        whitespace, message.id
                    ))
                    .unwrap();
            } else {
                assert_eq!(message.html_state, "missing");
            }
            let mock = MockP15::new();
            *mock.load.borrow_mut() = Box::new(|kind, _| {
                assert_eq!(kind, SmimeKind::Encrypted);
                Ok(SmimeBytes {
                    bytes: Ok(detached_der()),
                    fetched: false,
                    from_local: true,
                })
            });
            *mock.fetch.borrow_mut() = Box::new(move |_, _, message, force| {
                assert!(!force);
                message.body_html = Some("<p>fresh detached HTML</p>".to_string());
                message.html_state = "full".to_string();
                Ok(FetchOutcome {
                    fetched: true,
                    truncated: false,
                    warning: None,
                })
            });
            *mock.verify.borrow_mut() = Box::new(|message, bytes, fetched| {
                assert_eq!(bytes, detached_der());
                assert!(!fetched);
                assert_eq!(
                    message.body_html.as_deref(),
                    Some("<p>fresh detached HTML</p>")
                );
                let mut outcome = inner_html_outcome(
                    SmimeKind::Signed,
                    SmimeStatus::Verified,
                    "<p>fresh detached HTML</p>",
                    false,
                );
                outcome.fetched = fetched;
                outcome
            });
            let content = load_p15_content(&store, &identity, false, &mock).unwrap();
            assert_eq!(
                mock.fetch_calls.borrow().as_slice(),
                &[false],
                "case={case}"
            );
            assert_eq!(
                content.body_html(),
                Some("<p>fresh detached HTML</p>"),
                "case={case}"
            );
        }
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
        let enveloped = enveloped_der();
        let expected_bytes = enveloped.clone();
        *mock.load.borrow_mut() = Box::new(move |kind, mode| {
            assert_eq!(kind, SmimeKind::Encrypted);
            assert_eq!(mode, SmimeLoadMode::LocalPreferred);
            Ok(SmimeBytes {
                bytes: Ok(enveloped.clone()),
                fetched: false,
                from_local: true,
            })
        });
        *mock.decrypt.borrow_mut() = Box::new(move |bytes, fetched| {
            assert_eq!(bytes, expected_bytes.as_slice());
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
        let old_der = enveloped_der();
        let new_der = enveloped_der_with_version(1);
        let load_old = old_der.clone();
        let load_new = new_der.clone();
        *mock.load.borrow_mut() = Box::new(move |_, mode| match mode {
            SmimeLoadMode::LocalOnly => Ok(SmimeBytes {
                bytes: Ok(load_old.clone()),
                fetched: false,
                from_local: true,
            }),
            SmimeLoadMode::NetworkOnly => Ok(SmimeBytes {
                bytes: Ok(load_new.clone()),
                fetched: true,
                from_local: false,
            }),
            other => panic!("unexpected mode {other:?}"),
        });
        *mock.decrypt.borrow_mut() = Box::new(move |bytes, fetched| {
            let html = if bytes == new_der.as_slice() {
                assert!(fetched);
                "<p>new inner</p>"
            } else {
                assert_eq!(bytes, old_der.as_slice());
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
        let old_der = enveloped_der();
        *mock.load.borrow_mut() = Box::new(move |_, mode| match mode {
            SmimeLoadMode::LocalOnly => Ok(SmimeBytes {
                bytes: Ok(old_der.clone()),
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
        let old = opaque_signed_der();
        let new = detached_der(); // different bytes but verify mock controls result
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|kind, mode| {
            assert_eq!(kind, SmimeKind::Signed);
            match mode {
                SmimeLoadMode::LocalPreferred => Ok(SmimeBytes {
                    bytes: Ok(opaque_signed_der()),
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
                bytes: Ok(opaque_signed_der()),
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

    #[test]
    fn cms_structure_overrides_swapped_p7m_p7s_filenames() {
        // 名为 smime.p7m 的 detached signedData：必须走 detached 验签，不得解密。
        let (_db, store, folder_id) = setup("swap-p7m-detached");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:swap-p7m",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:swap-p7m:1", Some(20))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|kind, _| {
            assert_eq!(kind, SmimeKind::Encrypted);
            Ok(SmimeBytes {
                bytes: Ok(detached_der()),
                fetched: false,
                from_local: true,
            })
        });
        *mock.decrypt.borrow_mut() = Box::new(|_, _| panic!("p7m-named detached must not decrypt"));
        let verify_calls = std::rc::Rc::new(RefCell::new(Vec::<Vec<u8>>::new()));
        let verify_calls_clone = verify_calls.clone();
        *mock.verify.borrow_mut() = Box::new(move |_, bytes, fetched| {
            verify_calls_clone.borrow_mut().push(bytes.to_vec());
            let mut outcome = inner_html_outcome(
                SmimeKind::Signed,
                SmimeStatus::Verified,
                "<p>detached verified</p>",
                false,
            );
            outcome.fetched = fetched;
            outcome
        });
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert_eq!(verify_calls.borrow().as_slice(), &[detached_der()]);
        assert!(!content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>outer html</p>"));
        assert_eq!(
            content.smime.as_ref().unwrap().status,
            SmimeStatus::Verified
        );
        assert!(mock.fetch_calls.borrow().is_empty());

        // 名为 smime.p7s 的 enveloped-data：必须走权威解密，不得按 detached 验签。
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:swap-p7s",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("signed"),
            vec![attachment("smime.p7s", "1:swap-p7s:1", Some(20))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|kind, _| {
            assert_eq!(kind, SmimeKind::Signed);
            Ok(SmimeBytes {
                bytes: Ok(enveloped_der()),
                fetched: false,
                from_local: true,
            })
        });
        *mock.verify.borrow_mut() =
            Box::new(|_, _, _| panic!("p7s-named enveloped must not verify"));
        let decrypt_calls = std::rc::Rc::new(RefCell::new(Vec::<Vec<u8>>::new()));
        let decrypt_calls_clone = decrypt_calls.clone();
        *mock.decrypt.borrow_mut() = Box::new(move |bytes, _| {
            decrypt_calls_clone.borrow_mut().push(bytes.to_vec());
            inner_html_outcome(
                SmimeKind::Encrypted,
                SmimeStatus::Decrypted,
                "<p>decrypted inner</p>",
                true,
            )
        });
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert_eq!(decrypt_calls.borrow().as_slice(), &[enveloped_der()]);
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), Some("<p>decrypted inner</p>"));
        assert!(mock.fetch_calls.borrow().is_empty());
    }

    #[test]
    fn detached_fetch_reverifies_with_real_verify_signed_bytes_using_html_candidate() {
        let (_db, store, folder_id) = setup("detached-real-html");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:real-html",
            Some("old outer text"),
            "full",
            None,
            Some("signed"),
            vec![attachment("smime.p7s", "1:real-html:1", Some(20))],
        );
        let fresh_html = "<p>fresh signed HTML</p>";
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, _| {
            Ok(SmimeBytes {
                bytes: Ok(detached_der()),
                fetched: false,
                from_local: true,
            })
        });
        *mock.fetch.borrow_mut() = Box::new(move |_, _, message, force| {
            assert!(force);
            message.body_html = Some(fresh_html.to_string());
            message.html_state = "full".to_string();
            Ok(FetchOutcome {
                fetched: true,
                truncated: false,
                warning: None,
            })
        });
        let checked = std::rc::Rc::new(RefCell::new(Vec::new()));
        let checked_clone = checked.clone();
        // 用 pfx_path 强制走可注入 CommandRunner 的 openssl 分支，Windows 上也验证候选
        // HTML 传入验签命令（未配置 pfx_path 时 Windows 会走原生证书库路径）。
        let verify_config = SmimeConfig {
            pfx_path: Some(PathBuf::from("synthetic-test-only.pfx")),
            ..SmimeConfig::default()
        };
        *mock.verify.borrow_mut() = Box::new(move |message, bytes, fetched| {
            assert_eq!(message.body_text.as_deref(), Some("old outer text"));
            let runner = HtmlCandidateRunner {
                expected: fresh_html.as_bytes().to_vec(),
                checked: checked_clone.clone(),
            };
            smime_service::verify_signed_bytes(
                message,
                bytes,
                &verify_config,
                &runner,
                fetched,
                crate::smime::MAX_MIME_TOTAL_BYTES,
            )
        });
        let content = load_p15_content(&store, &identity, true, &mock).unwrap();
        assert_eq!(mock.fetch_calls.borrow().as_slice(), &[true]);
        assert_eq!(content.body_html(), Some(fresh_html));
        assert_eq!(
            content.smime.as_ref().unwrap().status,
            SmimeStatus::Verified
        );
        assert!(
            checked
                .borrow()
                .iter()
                .any(|bytes| bytes == fresh_html.as_bytes()),
            "real openssl cms --verify must receive fresh HTML candidate, got {:?}",
            checked.borrow()
        );
    }

    #[test]
    fn encrypted_missing_p7m_returns_smime_error_without_outer_fallback_or_fetch() {
        let (_db, store, folder_id) = setup("encrypted-missing");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:enc-missing",
            Some("outer plain"),
            "full",
            Some(("<p>outer html</p>", "full")),
            Some("encrypted"),
            vec![],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, _| panic!("missing p7m must not load"));
        *mock.decrypt.borrow_mut() = Box::new(|_, _| panic!("missing p7m must not decrypt"));
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert!(mock.load_calls.borrow().is_empty());
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), None);
        assert_eq!(content.body_text(), None);
        let smime = content.smime.as_ref().unwrap();
        assert!(smime
            .error
            .as_deref()
            .unwrap_or("")
            .contains("has no smime.p7m attachment"));
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("has no smime.p7m attachment")));
    }

    #[test]
    fn encrypted_credential_failure_returns_auth_without_local_content_and_degrades_with_local_content(
    ) {
        // 无本地正文/HTML/可用 S/MIME：认证错误必须以 Auth 类别向上传播。
        let (_db, store, folder_id) = setup("encrypted-auth-none");
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:enc-auth-none",
            None,
            "missing",
            None,
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:enc-auth-none:1", Some(10))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, _| Err(Error::Auth("no credentials".to_string())));
        let err = load_p15_content(&store, &identity, false, &mock).unwrap_err();
        assert!(matches!(err, Error::Auth(_)), "err={err:?}");
        assert!(mock.fetch_calls.borrow().is_empty());

        // 本地有正文：降级为 exit 0 的 S/MIME 错误视图，不 Fetch 外层。
        let (_message, identity) = create_message(
            &store,
            folder_id,
            "1:enc-auth-local-body",
            Some("locally cached body"),
            "full",
            Some(("<p>locally cached html</p>", "full")),
            Some("encrypted"),
            vec![attachment("smime.p7m", "1:enc-auth-local-body:1", Some(10))],
        );
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, _| Err(Error::Auth("no credentials".to_string())));
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert!(content.authoritative_inner);
        assert_eq!(content.body_html(), None);
        assert_eq!(content.body_text(), None);
        assert!(content
            .smime
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or("")
            .contains("credentials"));
        assert!(content
            .warnings
            .iter()
            .any(|warning| warning.contains("credentials")));

        // 无正文/HTML 但本地存在可读 S/MIME 附件：同样属于本地可用内容，降级 exit 0。
        let db = TempDb::new("encrypted-auth-local-smime");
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
        let folder_id = folders[0].id;
        let (message, identity) = create_message(
            &store,
            folder_id,
            "1:enc-auth-local-smime",
            None,
            "missing",
            None,
            Some("encrypted"),
            vec![attachment(
                "smime.p7m",
                "1:enc-auth-local-smime:1",
                Some(10),
            )],
        );
        let local_path = db.dir.join("local-smime.p7m");
        fs::write(&local_path, b"local p7m bytes").unwrap();
        mark_attachment_local(&store, message.id, &local_path.to_string_lossy());
        let mock = MockP15::new();
        *mock.load.borrow_mut() = Box::new(|_, _| Err(Error::Auth("no credentials".to_string())));
        let content = load_p15_content(&store, &identity, false, &mock).unwrap();
        assert!(mock.fetch_calls.borrow().is_empty());
        assert!(content.authoritative_inner);
        assert!(content
            .smime
            .as_ref()
            .unwrap()
            .error
            .as_deref()
            .unwrap_or("")
            .contains("credentials"));
    }
}
