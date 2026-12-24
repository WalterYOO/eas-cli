//! Windows 原生证书库 S/MIME 后端（P10c）。
//!
//! - 统一入口在 `smime.rs`：未配置 `pfx_path` 且运行在 Windows 时走本模块，
//!   配置 `pfx_path` 仍走 openssl（优先级不变）。
//! - 证书选择、错误映射与 pipeline 衔接为纯 Rust 逻辑，便于离线单测；
//!   CryptoAPI 调用集中在本文件 `#[cfg(windows)]` 的薄封装里。
//! - 只读取 `CurrentUser\My`（只读），私钥只通过系统证书库/CNG 使用，不导出、不落临时文件。

use crate::config::SmimeConfig;
use crate::error::{Error, Result};
use crate::smime::{
    DecryptedSmime, OpaqueVerify, SignerInfo, SmimeBackend, SmimeVerifyStatus, VerifyOutcome,
};

/// Windows 当前用户个人证书库。
pub(crate) const WINDOWS_STORE_DISPLAY: &str = "CurrentUser\\My";
const NO_CA_WARNING: &str = "certificate chain was not verified (no [smime] ca_file configured)";
const CHAIN_FAILED_WARNING: &str =
    "signed content extracted with -noverify; certificate chain verification failed";

// ---------------------------------------------------------------------------
// 证书身份选择（纯逻辑）
// ---------------------------------------------------------------------------

/// 从证书库枚举出的候选身份元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdentityCandidate {
    /// 大写十六进制 SHA-1 指纹（无分隔符）。
    pub thumbprint: String,
    /// 证书中的邮箱（Subject email + SAN rfc822Name，保留原始形式）。
    pub emails: Vec<String>,
    /// 生效时间（Unix 秒）。
    pub not_before: i64,
    /// 过期时间（Unix 秒）。
    pub not_after: i64,
    pub has_private_key: bool,
    pub allows_email_protection: bool,
}

/// 身份选择失败原因（文案包含 `[smime] cert_thumbprint` 提示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IdentitySelectError {
    InvalidThumbprint {
        value: String,
    },
    ThumbprintNotFound {
        thumbprint: String,
    },
    ThumbprintNotUsable {
        thumbprint: String,
        account: String,
        reason: &'static str,
    },
    NoMatch {
        account: String,
    },
    Ambiguous {
        account: String,
        thumbprints: Vec<String>,
    },
}

impl std::fmt::Display for IdentitySelectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidThumbprint { value } => write!(
                f,
                "[smime] cert_thumbprint {value:?} is not a valid SHA-1 certificate thumbprint \
                 (expected 40 hex characters; colons, spaces and dashes are ignored)"
            ),
            Self::ThumbprintNotFound { thumbprint } => write!(
                f,
                "no certificate with thumbprint {thumbprint} was found in Windows certificate store {WINDOWS_STORE_DISPLAY}"
            ),
            Self::ThumbprintNotUsable {
                thumbprint,
                account,
                reason,
            } => write!(
                f,
                "certificate {thumbprint} in Windows certificate store {WINDOWS_STORE_DISPLAY} \
                 cannot be used for {account}: {reason}; set [smime] cert_thumbprint to a usable \
                 identity or import a certificate with its private key"
            ),
            Self::NoMatch { account } => write!(
                f,
                "no usable S/MIME identity for {account} in Windows certificate store \
                 {WINDOWS_STORE_DISPLAY} (need a currently valid certificate with a private key \
                 and either no EKU or EKU containing emailProtection); set [smime] cert_thumbprint \
                 to select a specific certificate"
            ),
            Self::Ambiguous {
                account,
                thumbprints,
            } => write!(
                f,
                "multiple S/MIME identities for {account} in Windows certificate store \
                 {WINDOWS_STORE_DISPLAY} have the same expiry; set [smime] cert_thumbprint to one of: {}",
                thumbprints.join(", ")
            ),
        }
    }
}

impl std::error::Error for IdentitySelectError {}

/// 归一化证书指纹：去掉冒号/空格/连字符并转大写；要求 40 位十六进制 SHA-1。
pub(crate) fn normalize_thumbprint(input: &str) -> Option<String> {
    let cleaned: String = input
        .chars()
        .filter(|ch| !matches!(ch, ':' | '-' | ' ' | '\t' | '\n' | '\r'))
        .collect();
    if cleaned.len() != 40 || !cleaned.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(cleaned.to_ascii_uppercase())
}

fn normalized_email(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}

fn unusable_reason(
    candidate: &IdentityCandidate,
    account_lower: &str,
    now: i64,
) -> Option<&'static str> {
    if !candidate.has_private_key {
        return Some("no private key is associated with the certificate");
    }
    if now < candidate.not_before {
        return Some("certificate is not yet valid");
    }
    if now > candidate.not_after {
        return Some("certificate has expired");
    }
    if !candidate.allows_email_protection {
        return Some("certificate EKU does not include emailProtection");
    }
    if account_lower.is_empty()
        || !candidate
            .emails
            .iter()
            .any(|email| normalized_email(email) == account_lower)
    {
        return Some("certificate email address does not match the account");
    }
    None
}

/// 从候选证书中选择签名身份：
/// - 配置了 `cert_thumbprint` 时只按指纹定位，并要求该证书满足全部可用条件；
/// - 否则筛选有私钥、有效期内、EKU 允许 emailProtection、邮箱匹配的证书，
///   取 `NotAfter` 最新的一张；并列最新则报错要求配置 `cert_thumbprint`。
pub(crate) fn select_identity<'a>(
    candidates: &'a [IdentityCandidate],
    account_email: &str,
    thumbprint: Option<&str>,
    now: i64,
) -> std::result::Result<&'a IdentityCandidate, IdentitySelectError> {
    let account = normalized_email(account_email);
    if let Some(raw) = thumbprint {
        let Some(normalized) = normalize_thumbprint(raw) else {
            return Err(IdentitySelectError::InvalidThumbprint {
                value: raw.to_string(),
            });
        };
        let candidate = candidates
            .iter()
            .find(|candidate| candidate.thumbprint.eq_ignore_ascii_case(&normalized))
            .ok_or_else(|| IdentitySelectError::ThumbprintNotFound {
                thumbprint: normalized.clone(),
            })?;
        if let Some(reason) = unusable_reason(candidate, &account, now) {
            return Err(IdentitySelectError::ThumbprintNotUsable {
                thumbprint: normalized,
                account,
                reason,
            });
        }
        return Ok(candidate);
    }

    let matching: Vec<&IdentityCandidate> = candidates
        .iter()
        .filter(|candidate| unusable_reason(candidate, &account, now).is_none())
        .collect();
    if matching.is_empty() {
        return Err(IdentitySelectError::NoMatch { account });
    }
    let newest_expiry = matching
        .iter()
        .map(|candidate| candidate.not_after)
        .max()
        .unwrap_or(i64::MIN);
    let newest: Vec<&IdentityCandidate> = matching
        .into_iter()
        .filter(|candidate| candidate.not_after == newest_expiry)
        .collect();
    if newest.len() == 1 {
        return Ok(newest[0]);
    }
    let mut thumbprints: Vec<String> = newest
        .into_iter()
        .map(|candidate| candidate.thumbprint.clone())
        .collect();
    thumbprints.sort();
    Err(IdentitySelectError::Ambiguous {
        account,
        thumbprints,
    })
}

#[cfg(windows)]
fn identity_error(err: IdentitySelectError) -> Error {
    Error::Config(err.to_string())
}

// ---------------------------------------------------------------------------
// 错误映射（纯逻辑）
// ---------------------------------------------------------------------------

/// 常见 Windows/CryptoAPI 错误码的友好说明。
pub(crate) fn windows_error_hint(code: u32) -> Option<&'static str> {
    match code {
        1168 => Some("requested item was not found"),
        1312 => Some(
            "the current logon session cannot access the certificate store; \
             run from an interactive desktop session",
        ),
        // CRYPT_E_BAD_ENCODE
        0x8009_2002 => Some("the S/MIME message could not be decoded (ASN.1/CMS encoding error)"),
        // CRYPT_E_FILE_ERROR
        0x8009_2003 => Some("a certificate or message file could not be read"),
        // CRYPT_E_NO_DECRYPT_CERT
        0x8009_200C => Some(
            "no certificate with a matching private key is available to decrypt the message in the Windows certificate store; \
             import your S/MIME certificate with its private key or configure [smime] pfx_path",
        ),
        // CRYPT_E_NO_SIGNER
        0x8009_200E => Some("the S/MIME message has no signer information"),
        // CRYPT_E_NOT_FOUND
        0x8009_2004 => Some(
            "the requested certificate or private key was not found in the Windows certificate store; \
             import your S/MIME certificate with its private key or configure [smime] pfx_path",
        ),
        // NTE_NO_KEY
        0x8009_000D => Some(
            "no private key is associated with the certificate in the Windows certificate store",
        ),
        // NTE_BAD_KEYSET
        0x8009_0016 => Some(
            "the private key container could not be opened or does not exist; \
             import your S/MIME certificate with its private key or configure [smime] pfx_path",
        ),
        0x8009_0010 => Some(
            "the private key is not accessible (permission denied or protected by a PIN/smart card)",
        ),
        0x8009_200D => Some("the S/MIME message could not be decoded"),
        0x8009_310B => Some("the S/MIME data is malformed (ASN.1 error)"),
        1223 => Some("the operation was canceled"),
        _ => None,
    }
}

/// 格式化 Windows 错误（上下文 + 友好提示 + 十六进制错误码）。
pub(crate) fn format_windows_error(context: &str, code: u32) -> String {
    match windows_error_hint(code) {
        Some(hint) => format!("{context}: {hint} (Windows error 0x{code:08X})"),
        None => format!("{context}: Windows error 0x{code:08X}"),
    }
}

/// 格式化证书链校验失败（Windows trust error 或 policy error）。
pub(crate) fn describe_chain_error(code: u32) -> String {
    let known = match code {
        0x800B_0109 => Some("untrusted root certificate (not present in [smime] ca_file)"),
        0x800B_0101 => Some("certificate has expired or is not yet valid"),
        0x800B_010A => {
            Some("certificate chain could not be built (incomplete chain or missing issuer)")
        }
        0x800B_0110 => Some("certificate is not valid for the requested usage"),
        _ => None,
    };
    if let Some(message) = known {
        return format!("{message} (0x{code:08X})");
    }
    if code & 0x8000_0000 != 0 {
        return format!("certificate chain verification failed (0x{code:08X})");
    }
    let mut parts: Vec<&str> = Vec::new();
    if code & 0x20 != 0 {
        parts.push("untrusted root certificate (not present in [smime] ca_file)");
    }
    if code & 0x0400_0000 != 0 {
        parts.push("certificate is explicitly distrusted");
    }
    if code & 0x1 != 0 || code & 0x2 != 0 {
        parts.push("certificate is expired or not yet valid");
    }
    if code & 0x4 != 0 {
        parts.push("certificate has been revoked");
    }
    if code & 0x8 != 0 {
        parts.push("certificate signature is invalid");
    }
    if code & 0x10 != 0 {
        parts.push("certificate is not valid for the requested usage");
    }
    if code & 0x0001_0000 != 0 {
        parts.push("incomplete certificate chain");
    }
    if code & 0x80 != 0 {
        parts.push("certificate chain contains a loop");
    }
    if parts.is_empty() {
        format!("certificate chain verification failed (0x{code:08X})")
    } else {
        format!("{} (0x{code:08X})", parts.join("; "))
    }
}

fn check_ca_file_config(config: &SmimeConfig) -> std::result::Result<(), String> {
    if let Some(ca_file) = &config.ca_file {
        if !ca_file.is_file() {
            return Err(format!("[smime] ca_file not found: {}", ca_file.display()));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 后端 trait 与 pipeline
// ---------------------------------------------------------------------------

/// 验签成功后返回的签名者证书与摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DetachedVerificationOk {
    pub signer_cert_der: Vec<u8>,
    pub embedded_certs_der: Vec<Vec<u8>>,
    pub signer: Option<SignerInfo>,
}

/// opaque 验签成功后返回的内层内容、签名者证书与摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpaqueVerificationOk {
    pub content: Vec<u8>,
    pub signer_cert_der: Vec<u8>,
    pub embedded_certs_der: Vec<Vec<u8>>,
    pub signer: Option<SignerInfo>,
}

/// 原生证书库操作抽象：Windows 上由 CryptoAPI 实现，测试用 mock 实现。
pub(crate) trait WindowsStoreBackend {
    fn decrypt(&self, p7m_der: &[u8]) -> Result<Vec<u8>>;
    fn sign(&self, content: &[u8], account_email: &str, config: &SmimeConfig) -> Result<Vec<u8>>;
    fn encrypt(&self, content: &[u8], recipient_certs_der: &[Vec<u8>]) -> Result<Vec<u8>>;
    fn verify_detached_signature(
        &self,
        sig_der: &[u8],
        content: &[u8],
    ) -> std::result::Result<DetachedVerificationOk, String>;
    fn verify_opaque_signature(
        &self,
        der: &[u8],
    ) -> std::result::Result<OpaqueVerificationOk, String>;
    fn extract_signer_info(&self, sig_der: &[u8], detached: bool) -> Option<SignerInfo>;
    fn validate_signer_chain(
        &self,
        signer_cert_der: &[u8],
        embedded_certs_der: &[Vec<u8>],
        config: &SmimeConfig,
    ) -> std::result::Result<(), String>;
    fn identity_cert_der(&self, account_email: &str, config: &SmimeConfig) -> Result<Vec<u8>>;
}

pub(crate) fn decrypt_with_backend(
    backend: &dyn WindowsStoreBackend,
    p7m_der: &[u8],
) -> Result<DecryptedSmime> {
    if p7m_der.is_empty() {
        return Err(Error::InvalidInput(
            "S/MIME encrypted payload is empty".to_string(),
        ));
    }
    let bytes = backend.decrypt(p7m_der)?;
    if bytes.is_empty() {
        return Err(Error::Protocol(
            "Windows certificate store produced no output (empty decrypted payload)".to_string(),
        ));
    }
    Ok(DecryptedSmime {
        bytes,
        backend: SmimeBackend::WindowsStore,
    })
}

pub(crate) fn sign_with_backend(
    backend: &dyn WindowsStoreBackend,
    content: &[u8],
    account_email: &str,
    config: &SmimeConfig,
) -> Result<Vec<u8>> {
    let signed = backend.sign(content, account_email, config)?;
    if signed.is_empty() {
        return Err(Error::Protocol(
            "Windows certificate store produced empty signedData".to_string(),
        ));
    }
    Ok(signed)
}

pub(crate) fn encrypt_with_backend(
    backend: &dyn WindowsStoreBackend,
    content_bytes: &[u8],
    recipient_certs_der: &[Vec<u8>],
) -> Result<Vec<u8>> {
    if recipient_certs_der.is_empty() {
        return Err(Error::InvalidInput(
            "at least one recipient certificate is required for S/MIME encryption".to_string(),
        ));
    }
    for (index, der) in recipient_certs_der.iter().enumerate() {
        if der.is_empty() {
            return Err(Error::InvalidInput(format!(
                "recipient certificate #{index} is empty"
            )));
        }
    }
    let encrypted = backend.encrypt(content_bytes, recipient_certs_der)?;
    if encrypted.is_empty() {
        return Err(Error::Protocol(
            "Windows certificate store produced empty envelopedData".to_string(),
        ));
    }
    Ok(encrypted)
}

pub(crate) fn identity_cert_der_with_backend(
    backend: &dyn WindowsStoreBackend,
    account_email: &str,
    config: &SmimeConfig,
) -> Result<Vec<u8>> {
    let der = backend.identity_cert_der(account_email, config)?;
    if der.is_empty() {
        return Err(Error::Protocol(format!(
            "Windows certificate store identity for {account_email} has no encoded certificate"
        )));
    }
    Ok(der)
}

#[cfg(test)]
pub(crate) fn verify_detached_with_backend(
    backend: &dyn WindowsStoreBackend,
    sig_der: &[u8],
    candidates: &[Vec<u8>],
    config: &SmimeConfig,
) -> VerifyOutcome {
    let refs: Vec<&[u8]> = candidates.iter().map(Vec::as_slice).collect();
    verify_detached_candidates_with_backend(backend, sig_der, &refs, config)
}

fn verify_detached_candidates_with_backend(
    backend: &dyn WindowsStoreBackend,
    sig_der: &[u8],
    candidates: &[&[u8]],
    config: &SmimeConfig,
) -> VerifyOutcome {
    let signer = backend.extract_signer_info(sig_der, true);
    if let Err(message) = check_ca_file_config(config) {
        return VerifyOutcome {
            signer,
            ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, message)
        };
    }
    if candidates.is_empty() {
        return VerifyOutcome {
            status: SmimeVerifyStatus::Unverified,
            signer,
            warning: Some(
                "original signed content is not available; detached signature was not verified"
                    .to_string(),
            ),
            error: None,
        };
    }

    let mut last_diagnostic = String::new();
    for candidate in candidates {
        match backend.verify_detached_signature(sig_der, candidate) {
            Ok(verified) => {
                let signer = verified.signer.or(signer);
                if config.ca_file.is_some() {
                    match backend.validate_signer_chain(
                        &verified.signer_cert_der,
                        &verified.embedded_certs_der,
                        config,
                    ) {
                        Ok(()) => {
                            return VerifyOutcome {
                                status: SmimeVerifyStatus::Valid,
                                signer,
                                warning: None,
                                error: None,
                            }
                        }
                        Err(chain_error) => {
                            return VerifyOutcome {
                                status: SmimeVerifyStatus::Invalid,
                                signer,
                                warning: None,
                                error: Some(format!(
                                    "detached signature verification failed: certificate chain verification failed: {chain_error}"
                                )),
                            }
                        }
                    }
                }
                return VerifyOutcome {
                    status: SmimeVerifyStatus::Valid,
                    signer,
                    warning: Some(NO_CA_WARNING.to_string()),
                    error: None,
                };
            }
            Err(diagnostic) => last_diagnostic = diagnostic,
        }
    }

    let detail = if last_diagnostic.is_empty() {
        "Windows detached signature verification failed".to_string()
    } else {
        last_diagnostic
    };
    VerifyOutcome {
        status: SmimeVerifyStatus::Invalid,
        signer,
        warning: None,
        error: Some(format!("detached signature verification failed: {detail}")),
    }
}

pub(crate) fn verify_opaque_with_backend(
    backend: &dyn WindowsStoreBackend,
    der: &[u8],
    config: &SmimeConfig,
) -> OpaqueVerify {
    let signer = backend.extract_signer_info(der, false);
    if let Err(message) = check_ca_file_config(config) {
        return OpaqueVerify {
            outcome: VerifyOutcome {
                signer,
                ..VerifyOutcome::error(SmimeVerifyStatus::Unverified, message)
            },
            content: None,
        };
    }
    match backend.verify_opaque_signature(der) {
        Ok(verified) => {
            let signer = verified.signer.or(signer);
            let content = Some(verified.content);
            if config.ca_file.is_some() {
                match backend.validate_signer_chain(
                    &verified.signer_cert_der,
                    &verified.embedded_certs_der,
                    config,
                ) {
                    Ok(()) => OpaqueVerify {
                        outcome: VerifyOutcome {
                            status: SmimeVerifyStatus::Valid,
                            signer,
                            warning: None,
                            error: None,
                        },
                        content,
                    },
                    Err(chain_error) => OpaqueVerify {
                        outcome: VerifyOutcome {
                            status: SmimeVerifyStatus::Invalid,
                            signer,
                            warning: Some(CHAIN_FAILED_WARNING.to_string()),
                            error: Some(format!(
                                "certificate chain verification failed: {chain_error}"
                            )),
                        },
                        content,
                    },
                }
            } else {
                OpaqueVerify {
                    outcome: VerifyOutcome {
                        status: SmimeVerifyStatus::Valid,
                        signer,
                        warning: Some(NO_CA_WARNING.to_string()),
                        error: None,
                    },
                    content,
                }
            }
        }
        Err(diagnostic) => OpaqueVerify {
            outcome: VerifyOutcome {
                status: SmimeVerifyStatus::Invalid,
                signer,
                warning: None,
                error: Some(format!("signature verification failed: {diagnostic}")),
            },
            content: None,
        },
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use crate::smime::signer_info_from_parts;

    use std::ffi::CStr;
    use std::fs;
    use std::mem::size_of;
    use std::ptr;
    use std::slice;

    use chrono::Utc;
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, FILETIME,
    };
    use windows_sys::Win32::Security::Cryptography::{
        szOID_BASIC_CONSTRAINTS2, szOID_NIST_AES128_CBC, szOID_NIST_sha256,
        szOID_PKIX_KP_EMAIL_PROTECTION, CertAddEncodedCertificateToStore, CertCloseStore,
        CertCreateCertificateChainEngine, CertCreateCertificateContext,
        CertDuplicateCertificateContext, CertEnumCertificatesInStore, CertFreeCertificateChain,
        CertFreeCertificateChainEngine, CertFreeCertificateContext, CertGetCertificateChain,
        CertGetCertificateContextProperty, CertGetEnhancedKeyUsage, CertGetNameStringW,
        CertNameToStrW, CertOpenStore, CertVerifyCertificateChainPolicy, CryptDecodeObjectEx,
        CryptDecryptMessage, CryptEncryptMessage, CryptMsgClose, CryptMsgGetParam,
        CryptMsgOpenToDecode, CryptMsgUpdate, CryptSignMessage, CryptVerifyCertificateSignatureEx,
        CryptVerifyDetachedMessageSignature, CryptVerifyMessageSignature,
        CERT_BASIC_CONSTRAINTS2_INFO, CERT_CHAIN_CACHE_END_CERT,
        CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL, CERT_CHAIN_CONTEXT, CERT_CHAIN_DISABLE_AIA,
        CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE, CERT_CHAIN_ENGINE_CONFIG, CERT_CHAIN_PARA,
        CERT_CHAIN_POLICY_BASE, CERT_CHAIN_POLICY_PARA, CERT_CHAIN_POLICY_STATUS, CERT_CONTEXT,
        CERT_HASH_PROP_ID, CERT_KEY_PROV_INFO_PROP_ID, CERT_NAME_EMAIL_TYPE, CERT_SIMPLE_NAME_STR,
        CERT_STORE_ADD_ALWAYS, CERT_STORE_PROV_MEMORY, CERT_STORE_PROV_SYSTEM_W,
        CERT_STORE_READONLY_FLAG, CERT_SYSTEM_STORE_CURRENT_USER_ID,
        CERT_SYSTEM_STORE_LOCATION_SHIFT, CMSG_CERT_COUNT_PARAM, CMSG_CERT_PARAM,
        CMSG_DETACHED_FLAG, CMSG_SIGNER_COUNT_PARAM, CMSG_SIGNER_INFO, CMSG_SIGNER_INFO_PARAM,
        CRYPT_ALGORITHM_IDENTIFIER, CRYPT_DECRYPT_MESSAGE_PARA, CRYPT_ENCRYPT_MESSAGE_PARA,
        CRYPT_INTEGER_BLOB, CRYPT_SIGN_MESSAGE_PARA, CRYPT_VERIFY_CERT_SIGN_ISSUER_CERT,
        CRYPT_VERIFY_CERT_SIGN_SUBJECT_CERT, CRYPT_VERIFY_MESSAGE_PARA, CTL_USAGE,
        HCERTCHAINENGINE, HCERTSTORE, PKCS_7_ASN_ENCODING, USAGE_MATCH_TYPE_AND, X509_ASN_ENCODING,
    };
    use windows_sys::Win32::Security::Cryptography::{
        CERT_TRUST_IS_OFFLINE_REVOCATION, CERT_TRUST_REVOCATION_STATUS_UNKNOWN,
    };

    const MY_STORE_W: [u16; 3] = [b'M' as u16, b'y' as u16, 0];

    /// CryptoAPI 证书库后端（薄封装）。
    pub(crate) struct WindowsCertStore;

    struct StoreHandle(HCERTSTORE);

    impl Drop for StoreHandle {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() {
                    CertCloseStore(self.0, 0);
                }
            }
        }
    }

    struct CertContext(*mut CERT_CONTEXT);

    impl Drop for CertContext {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() {
                    CertFreeCertificateContext(self.0);
                }
            }
        }
    }

    struct MsgHandle(*mut core::ffi::c_void);

    impl Drop for MsgHandle {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() {
                    CryptMsgClose(self.0);
                }
            }
        }
    }

    struct ChainEngine(HCERTCHAINENGINE);

    impl Drop for ChainEngine {
        fn drop(&mut self) {
            if self.0 != 0 {
                unsafe {
                    CertFreeCertificateChainEngine(self.0);
                }
            }
        }
    }

    struct ChainContext(*mut CERT_CHAIN_CONTEXT);

    impl Drop for ChainContext {
        fn drop(&mut self) {
            unsafe {
                if !self.0.is_null() {
                    CertFreeCertificateChain(self.0);
                }
            }
        }
    }

    fn last_error() -> u32 {
        unsafe { GetLastError() }
    }

    fn is_more_data_error(code: u32) -> bool {
        code == ERROR_MORE_DATA || code == ERROR_INSUFFICIENT_BUFFER
    }

    unsafe fn open_my_store() -> Result<StoreHandle> {
        let flags = (CERT_SYSTEM_STORE_CURRENT_USER_ID << CERT_SYSTEM_STORE_LOCATION_SHIFT)
            | CERT_STORE_READONLY_FLAG;
        let store = CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            0,
            0,
            flags,
            MY_STORE_W.as_ptr() as *const core::ffi::c_void,
        );
        if store.is_null() {
            Err(Error::Protocol(format_windows_error(
                "failed to open Windows certificate store CurrentUser\\My",
                last_error(),
            )))
        } else {
            Ok(StoreHandle(store))
        }
    }

    unsafe fn open_memory_store() -> Result<StoreHandle> {
        let store = CertOpenStore(CERT_STORE_PROV_MEMORY, 0, 0, 0, ptr::null());
        if store.is_null() {
            Err(Error::Protocol(format_windows_error(
                "failed to open temporary Windows certificate store",
                last_error(),
            )))
        } else {
            Ok(StoreHandle(store))
        }
    }

    unsafe fn get_cert_property(cert: *const CERT_CONTEXT, property_id: u32) -> Option<Vec<u8>> {
        let mut size = 0u32;
        let ok = CertGetCertificateContextProperty(cert, property_id, ptr::null_mut(), &mut size);
        if ok == 0 {
            let err = last_error();
            if !is_more_data_error(err) && size == 0 {
                return None;
            }
        }
        if size == 0 {
            return Some(Vec::new());
        }
        let mut buffer = vec![0u8; size as usize];
        let mut written = size;
        if CertGetCertificateContextProperty(
            cert,
            property_id,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            &mut written,
        ) == 0
        {
            return None;
        }
        buffer.truncate(written as usize);
        Some(buffer)
    }

    unsafe fn cert_thumbprint(cert: *const CERT_CONTEXT) -> Option<String> {
        let digest = get_cert_property(cert, CERT_HASH_PROP_ID)?;
        if digest.is_empty() {
            return None;
        }
        let mut thumbprint = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut thumbprint, "{byte:02X}");
        }
        Some(thumbprint)
    }

    unsafe fn cert_has_private_key(cert: *const CERT_CONTEXT) -> bool {
        get_cert_property(cert, CERT_KEY_PROV_INFO_PROP_ID)
            .is_some_and(|property| !property.is_empty())
    }

    fn filetime_to_unix(filetime: FILETIME) -> i64 {
        let ticks = ((filetime.dwHighDateTime as u64) << 32) | filetime.dwLowDateTime as u64;
        (ticks / 10_000_000) as i64 - 11_644_473_600
    }

    unsafe fn cert_validity(cert: *const CERT_CONTEXT) -> (i64, i64) {
        let info = (*cert).pCertInfo;
        if info.is_null() {
            return (i64::MAX, i64::MIN);
        }
        (
            filetime_to_unix((*info).NotBefore),
            filetime_to_unix((*info).NotAfter),
        )
    }

    unsafe fn cert_allows_email_protection(cert: *const CERT_CONTEXT) -> bool {
        let mut size = 0u32;
        let ok = CertGetEnhancedKeyUsage(cert, 0, ptr::null_mut(), &mut size);
        if ok == 0 {
            let err = last_error();
            if !is_more_data_error(err) && size == 0 {
                return false;
            }
        }
        if size == 0 {
            // 无 EKU 扩展按 RFC 5280 视为不限用途（与 OpenSSL 的验证语义一致）。
            return true;
        }
        let words = (size as usize).div_ceil(size_of::<u64>());
        let mut buffer = vec![0u64; words];
        let mut written = size;
        let ok =
            CertGetEnhancedKeyUsage(cert, 0, buffer.as_mut_ptr() as *mut CTL_USAGE, &mut written);
        if ok == 0 {
            return false;
        }
        let usage = &*(buffer.as_ptr() as *const CTL_USAGE);
        if usage.cUsageIdentifier == 0 {
            // 证书存在但不含任何 EKU OID：按 RFC 5280 视为不限用途。
            return true;
        }
        if usage.rgpszUsageIdentifier.is_null() {
            return false;
        }
        let oids =
            slice::from_raw_parts(usage.rgpszUsageIdentifier, usage.cUsageIdentifier as usize);
        oids.iter().any(|oid| {
            if oid.is_null() {
                return false;
            }
            CStr::from_ptr(*oid as *const i8).to_bytes() == b"1.3.6.1.5.5.7.3.4"
        })
    }

    unsafe fn cert_name_to_string(cert: *const CERT_CONTEXT, issuer: bool) -> Option<String> {
        let info = (*cert).pCertInfo;
        if info.is_null() {
            return None;
        }
        let name = if issuer {
            (*info).Issuer
        } else {
            (*info).Subject
        };
        let needed = CertNameToStrW(
            X509_ASN_ENCODING,
            &name,
            CERT_SIMPLE_NAME_STR,
            ptr::null_mut(),
            0,
        );
        if needed == 0 {
            return None;
        }
        let mut buffer = vec![0u16; needed as usize];
        let written = CertNameToStrW(
            X509_ASN_ENCODING,
            &name,
            CERT_SIMPLE_NAME_STR,
            buffer.as_mut_ptr(),
            needed,
        );
        if written == 0 {
            return None;
        }
        let end = (written as usize).saturating_sub(1);
        let text = String::from_utf16_lossy(&buffer[..end]);
        let trimmed = text.trim().trim_end_matches('\0').trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    fn blob_to_name_string(blob: &CRYPT_INTEGER_BLOB) -> Option<String> {
        unsafe {
            let needed = CertNameToStrW(
                X509_ASN_ENCODING,
                blob,
                CERT_SIMPLE_NAME_STR,
                ptr::null_mut(),
                0,
            );
            if needed == 0 {
                return None;
            }
            let mut buffer = vec![0u16; needed as usize];
            let written = CertNameToStrW(
                X509_ASN_ENCODING,
                blob,
                CERT_SIMPLE_NAME_STR,
                buffer.as_mut_ptr(),
                needed,
            );
            if written == 0 {
                return None;
            }
            let end = (written as usize).saturating_sub(1);
            let text = String::from_utf16_lossy(&buffer[..end]);
            let trimmed = text.trim().trim_end_matches('\0').trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        }
    }

    unsafe fn cert_emails(cert: *const CERT_CONTEXT) -> Vec<String> {
        let needed = CertGetNameStringW(
            cert,
            CERT_NAME_EMAIL_TYPE,
            0,
            ptr::null(),
            ptr::null_mut(),
            0,
        );
        if needed <= 1 {
            return Vec::new();
        }
        let mut buffer = vec![0u16; needed as usize];
        let written = CertGetNameStringW(
            cert,
            CERT_NAME_EMAIL_TYPE,
            0,
            ptr::null(),
            buffer.as_mut_ptr(),
            needed,
        );
        if written == 0 {
            return Vec::new();
        }
        let end = (written as usize).saturating_sub(1);
        let text = String::from_utf16_lossy(&buffer[..end]);
        let mut emails: Vec<String> = Vec::new();
        for piece in text.split([';', ',']) {
            let piece = piece.trim().trim_matches('"');
            if piece.contains('@') && !emails.iter().any(|email| email.eq_ignore_ascii_case(piece))
            {
                emails.push(piece.to_string());
            }
        }
        emails
    }

    unsafe fn candidate_from_cert(cert: *const CERT_CONTEXT) -> Option<IdentityCandidate> {
        let thumbprint = cert_thumbprint(cert)?;
        let (not_before, not_after) = cert_validity(cert);
        let mut emails = cert_emails(cert);
        if let Some(subject) = cert_name_to_string(cert, false) {
            if let Some(email) = crate::smime::extract_email_from_dn(&subject) {
                if !emails
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(&email))
                {
                    emails.push(email);
                }
            }
        }
        Some(IdentityCandidate {
            thumbprint,
            emails,
            not_before,
            not_after,
            has_private_key: cert_has_private_key(cert),
            allows_email_protection: cert_allows_email_protection(cert),
        })
    }

    unsafe fn select_identity_context(
        store: HCERTSTORE,
        account_email: &str,
        config: &SmimeConfig,
    ) -> Result<CertContext> {
        let now = Utc::now().timestamp();
        let mut contexts: Vec<(IdentityCandidate, CertContext)> = Vec::new();
        let mut current: *mut CERT_CONTEXT = ptr::null_mut();
        loop {
            let cert = CertEnumCertificatesInStore(store, current);
            if cert.is_null() {
                break;
            }
            current = cert;
            if let Some(candidate) = candidate_from_cert(cert) {
                let duplicated = CertDuplicateCertificateContext(cert);
                if !duplicated.is_null() {
                    contexts.push((candidate, CertContext(duplicated)));
                }
            }
        }
        let candidates: Vec<IdentityCandidate> = contexts
            .iter()
            .map(|(candidate, _)| candidate.clone())
            .collect();
        match select_identity(
            &candidates,
            account_email,
            config.cert_thumbprint.as_deref(),
            now,
        ) {
            Ok(selected) => {
                let Some(index) = contexts
                    .iter()
                    .position(|(candidate, _)| candidate.thumbprint == selected.thumbprint)
                else {
                    return Err(Error::Protocol(
                        "selected S/MIME identity disappeared from Windows certificate store"
                            .to_string(),
                    ));
                };
                let (_, context) = contexts.swap_remove(index);
                Ok(context)
            }
            Err(err) => Err(identity_error(err)),
        }
    }

    unsafe fn cert_der(cert: *const CERT_CONTEXT) -> Vec<u8> {
        if (*cert).pbCertEncoded.is_null() || (*cert).cbCertEncoded == 0 {
            return Vec::new();
        }
        slice::from_raw_parts((*cert).pbCertEncoded, (*cert).cbCertEncoded as usize).to_vec()
    }

    fn blob_bytes(blob: &CRYPT_INTEGER_BLOB) -> &[u8] {
        if blob.cbData == 0 || blob.pbData.is_null() {
            &[]
        } else {
            unsafe { slice::from_raw_parts(blob.pbData, blob.cbData as usize) }
        }
    }

    fn blobs_equal(a: &CRYPT_INTEGER_BLOB, b: &CRYPT_INTEGER_BLOB) -> bool {
        blob_bytes(a) == blob_bytes(b)
    }

    unsafe fn cert_matches_signer(
        cert: *const CERT_CONTEXT,
        issuer: &CRYPT_INTEGER_BLOB,
        serial: &CRYPT_INTEGER_BLOB,
    ) -> bool {
        let info = (*cert).pCertInfo;
        if info.is_null() {
            return false;
        }
        blobs_equal(&(*info).Issuer, issuer) && blobs_equal(&(*info).SerialNumber, serial)
    }

    unsafe fn find_cert_by_issuer_serial(
        store: HCERTSTORE,
        issuer: &CRYPT_INTEGER_BLOB,
        serial: &CRYPT_INTEGER_BLOB,
    ) -> Option<CertContext> {
        let mut found: Option<CertContext> = None;
        let mut current: *mut CERT_CONTEXT = ptr::null_mut();
        loop {
            let cert = CertEnumCertificatesInStore(store, current);
            if cert.is_null() {
                break;
            }
            current = cert;
            if found.is_none() && cert_matches_signer(cert, issuer, serial) {
                let duplicated = CertDuplicateCertificateContext(cert);
                if !duplicated.is_null() {
                    found = Some(CertContext(duplicated));
                }
            }
        }
        found
    }

    unsafe fn signer_info_from_cert_context(cert: *const CERT_CONTEXT) -> Option<SignerInfo> {
        let subject = cert_name_to_string(cert, false);
        let issuer = cert_name_to_string(cert, true);
        let email = cert_emails(cert).into_iter().next();
        match signer_info_from_parts(subject, issuer) {
            Some(mut info) => {
                if info.email.is_none() {
                    info.email = email;
                }
                Some(info)
            }
            None => email.map(|email| SignerInfo {
                subject: None,
                issuer: None,
                email: Some(email),
            }),
        }
    }

    unsafe fn extract_signer_info_from_cms(der: &[u8], flags: u32) -> Option<SignerInfo> {
        let len = u32::try_from(der.len()).ok()?;
        let message = CryptMsgOpenToDecode(
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            flags,
            0,
            0,
            ptr::null(),
            ptr::null(),
        );
        if message.is_null() {
            return None;
        }
        let message = MsgHandle(message);
        if CryptMsgUpdate(message.0, der.as_ptr(), len, 1) == 0 {
            return None;
        }
        let mut signer_info_size = 0u32;
        if CryptMsgGetParam(
            message.0,
            CMSG_SIGNER_INFO_PARAM,
            0,
            ptr::null_mut(),
            &mut signer_info_size,
        ) == 0
            || signer_info_size == 0
        {
            return None;
        }
        let mut buffer = vec![0u64; (signer_info_size as usize).div_ceil(8)];
        let mut written = signer_info_size;
        if CryptMsgGetParam(
            message.0,
            CMSG_SIGNER_INFO_PARAM,
            0,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            &mut written,
        ) == 0
        {
            return None;
        }
        let signer_info = &*(buffer.as_ptr() as *const CMSG_SIGNER_INFO);

        let mut cert_count = 0u32;
        let mut cert_count_size = size_of::<u32>() as u32;
        let _ = CryptMsgGetParam(
            message.0,
            CMSG_CERT_COUNT_PARAM,
            0,
            (&mut cert_count as *mut u32).cast(),
            &mut cert_count_size,
        );
        let mut found_cert: Option<CertContext> = None;
        for index in 0..cert_count {
            let mut cert_size = 0u32;
            if CryptMsgGetParam(
                message.0,
                CMSG_CERT_PARAM,
                index,
                ptr::null_mut(),
                &mut cert_size,
            ) == 0
                || cert_size == 0
            {
                continue;
            }
            let mut cert_buffer = vec![0u8; cert_size as usize];
            let mut written_cert = cert_size;
            if CryptMsgGetParam(
                message.0,
                CMSG_CERT_PARAM,
                index,
                cert_buffer.as_mut_ptr() as *mut core::ffi::c_void,
                &mut written_cert,
            ) == 0
            {
                continue;
            }
            cert_buffer.truncate(written_cert as usize);
            let ctx = CertCreateCertificateContext(
                X509_ASN_ENCODING,
                cert_buffer.as_ptr(),
                cert_buffer.len() as u32,
            );
            if ctx.is_null() {
                continue;
            }
            let ctx = CertContext(ctx);
            if cert_matches_signer(ctx.0, &signer_info.Issuer, &signer_info.SerialNumber) {
                found_cert = Some(ctx);
                break;
            }
        }
        if found_cert.is_none() {
            if let Ok(store) = open_my_store() {
                found_cert = find_cert_by_issuer_serial(
                    store.0,
                    &signer_info.Issuer,
                    &signer_info.SerialNumber,
                );
            }
        }
        if let Some(cert) = found_cert {
            return signer_info_from_cert_context(cert.0);
        }
        signer_info_from_parts(None, blob_to_name_string(&signer_info.Issuer))
    }

    unsafe fn extract_signer_info_native(der: &[u8], detached: bool) -> Option<SignerInfo> {
        if der.is_empty() {
            return None;
        }
        let preferred = if detached { CMSG_DETACHED_FLAG } else { 0 };
        let alternate = if detached { 0 } else { CMSG_DETACHED_FLAG };
        extract_signer_info_from_cms(der, preferred)
            .or_else(|| extract_signer_info_from_cms(der, alternate))
    }

    /// 解码 CMS 消息并返回 `(签名者数量, 内嵌证书 DER 列表)`。
    unsafe fn cms_signer_count_and_certs(
        der: &[u8],
        detached: bool,
    ) -> Option<(u32, Vec<Vec<u8>>)> {
        let len = u32::try_from(der.len()).ok()?;
        let flags = if detached { CMSG_DETACHED_FLAG } else { 0 };
        let message = CryptMsgOpenToDecode(
            X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            flags,
            0,
            0,
            ptr::null(),
            ptr::null(),
        );
        if message.is_null() {
            return None;
        }
        let message = MsgHandle(message);
        if CryptMsgUpdate(message.0, der.as_ptr(), len, 1) == 0 {
            return None;
        }
        let mut signer_count = 0u32;
        let mut signer_count_size = size_of::<u32>() as u32;
        if CryptMsgGetParam(
            message.0,
            CMSG_SIGNER_COUNT_PARAM,
            0,
            (&mut signer_count as *mut u32).cast(),
            &mut signer_count_size,
        ) == 0
        {
            return None;
        }
        let mut cert_count = 0u32;
        let mut cert_count_size = size_of::<u32>() as u32;
        let _ = CryptMsgGetParam(
            message.0,
            CMSG_CERT_COUNT_PARAM,
            0,
            (&mut cert_count as *mut u32).cast(),
            &mut cert_count_size,
        );
        let mut certs = Vec::new();
        for index in 0..cert_count {
            let mut cert_size = 0u32;
            if CryptMsgGetParam(
                message.0,
                CMSG_CERT_PARAM,
                index,
                ptr::null_mut(),
                &mut cert_size,
            ) == 0
                || cert_size == 0
            {
                continue;
            }
            let mut cert_buffer = vec![0u8; cert_size as usize];
            let mut written = cert_size;
            if CryptMsgGetParam(
                message.0,
                CMSG_CERT_PARAM,
                index,
                cert_buffer.as_mut_ptr() as *mut core::ffi::c_void,
                &mut written,
            ) == 0
            {
                continue;
            }
            cert_buffer.truncate(written as usize);
            certs.push(cert_buffer);
        }
        Some((signer_count, certs))
    }

    unsafe fn cert_context_is_self_issued(cert: *const CERT_CONTEXT) -> bool {
        let info = (*cert).pCertInfo;
        !info.is_null() && blobs_equal(&(*info).Subject, &(*info).Issuer)
    }

    unsafe fn cert_context_is_self_signed(cert: *const CERT_CONTEXT) -> bool {
        if !cert_context_is_self_issued(cert) {
            return false;
        }
        CryptVerifyCertificateSignatureEx(
            0,
            X509_ASN_ENCODING,
            CRYPT_VERIFY_CERT_SIGN_SUBJECT_CERT,
            cert.cast(),
            CRYPT_VERIFY_CERT_SIGN_ISSUER_CERT,
            cert.cast(),
            0,
            ptr::null_mut(),
        ) != 0
    }

    unsafe fn cert_context_has_ca_basic_constraints(cert: *const CERT_CONTEXT) -> bool {
        let info = (*cert).pCertInfo;
        if info.is_null() || (*info).cExtension == 0 || (*info).rgExtension.is_null() {
            return false;
        }
        let extensions = slice::from_raw_parts((*info).rgExtension, (*info).cExtension as usize);
        for extension in extensions {
            if extension.pszObjId.is_null() {
                continue;
            }
            if CStr::from_ptr(extension.pszObjId as *const i8).to_bytes() != b"2.5.29.19" {
                continue;
            }
            if extension.Value.pbData.is_null() || extension.Value.cbData == 0 {
                return false;
            }
            let mut decoded: CERT_BASIC_CONSTRAINTS2_INFO = std::mem::zeroed();
            let mut decoded_size = size_of::<CERT_BASIC_CONSTRAINTS2_INFO>() as u32;
            let ok = CryptDecodeObjectEx(
                X509_ASN_ENCODING,
                szOID_BASIC_CONSTRAINTS2,
                extension.Value.pbData,
                extension.Value.cbData,
                0,
                ptr::null(),
                (&mut decoded as *mut CERT_BASIC_CONSTRAINTS2_INFO).cast(),
                &mut decoded_size,
            );
            return ok != 0 && decoded.fCA != 0;
        }
        false
    }

    unsafe fn cert_context_is_trusted_root_ca(cert: *const CERT_CONTEXT) -> bool {
        cert_context_is_self_signed(cert) && cert_context_has_ca_basic_constraints(cert)
    }

    unsafe fn der_is_trusted_root_ca(der: &[u8]) -> bool {
        let Ok(len) = u32::try_from(der.len()) else {
            return false;
        };
        let cert = CertCreateCertificateContext(X509_ASN_ENCODING, der.as_ptr(), len);
        if cert.is_null() {
            return false;
        }
        let cert = CertContext(cert);
        cert_context_is_trusted_root_ca(cert.0)
    }

    /// 用系统链引擎为待签名证书构建链，返回需要嵌入 CMS 的非根中间证书（不含自签根）。
    unsafe fn signer_chain_intermediates(
        signer: *const CERT_CONTEXT,
    ) -> std::result::Result<Vec<CertContext>, String> {
        let mut chain_para: CERT_CHAIN_PARA = std::mem::zeroed();
        chain_para.cbSize = size_of::<CERT_CHAIN_PARA>() as u32;
        let mut chain: *mut CERT_CHAIN_CONTEXT = ptr::null_mut();
        let flags = CERT_CHAIN_CACHE_END_CERT
            | CERT_CHAIN_DISABLE_AIA
            | CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL
            | CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE;
        if CertGetCertificateChain(
            0,
            signer,
            ptr::null(),
            ptr::null_mut(),
            &chain_para,
            flags,
            ptr::null(),
            &mut chain,
        ) == 0
        {
            return Err(format_windows_error(
                "failed to build signer certificate chain",
                last_error(),
            ));
        }
        if chain.is_null() {
            return Err("certificate chain builder returned no chain".to_string());
        }
        let chain = ChainContext(chain);
        let context = &*chain.0;
        let error_status = context.TrustStatus.dwErrorStatus;
        let ignored_status =
            CERT_TRUST_IS_OFFLINE_REVOCATION | CERT_TRUST_REVOCATION_STATUS_UNKNOWN;
        let fatal_status = error_status & !ignored_status;
        if fatal_status != 0 {
            return Err(format!(
                "signer certificate chain is not valid: {}",
                describe_chain_error(fatal_status)
            ));
        }
        if context.cChain == 0 || context.rgpChain.is_null() {
            return Err("certificate chain has no simple chain".to_string());
        }
        let simple = *context.rgpChain;
        if simple.is_null() {
            return Err("certificate chain contains a null simple chain".to_string());
        }
        let simple = &*simple;
        if simple.cElement == 0 || simple.rgpElement.is_null() {
            return Err("certificate chain contains no certificate elements".to_string());
        }
        let elements = slice::from_raw_parts(simple.rgpElement, simple.cElement as usize);
        let leaf = elements[0];
        if leaf.is_null() || (*leaf).pCertContext.is_null() {
            return Err("certificate chain leaf element is missing".to_string());
        }
        let mut intermediates = Vec::new();
        for element in elements.iter().skip(1) {
            if element.is_null() || (**element).pCertContext.is_null() {
                return Err("certificate chain contains an unsupported element".to_string());
            }
            let cert = (**element).pCertContext;
            if cert_context_is_trusted_root_ca(cert) {
                continue;
            }
            let duplicated = CertDuplicateCertificateContext(cert);
            if duplicated.is_null() {
                return Err(format_windows_error(
                    "failed to duplicate intermediate certificate context",
                    last_error(),
                ));
            }
            intermediates.push(CertContext(duplicated));
        }
        Ok(intermediates)
    }

    unsafe fn windows_decrypt(p7m_der: &[u8]) -> Result<Vec<u8>> {
        let store = open_my_store()?;
        let mut stores = [store.0];
        let para = CRYPT_DECRYPT_MESSAGE_PARA {
            cbSize: size_of::<CRYPT_DECRYPT_MESSAGE_PARA>() as u32,
            dwMsgAndCertEncodingType: X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            cCertStore: 1,
            rghCertStore: stores.as_mut_ptr(),
        };
        let input_len = u32::try_from(p7m_der.len()).map_err(|_| {
            Error::InvalidInput("S/MIME encrypted payload is too large".to_string())
        })?;
        let mut out_len = 0u32;
        let first = CryptDecryptMessage(
            &para,
            p7m_der.as_ptr(),
            input_len,
            ptr::null_mut(),
            &mut out_len,
            ptr::null_mut(),
        );
        if first == 0 {
            let err = last_error();
            if !is_more_data_error(err) || out_len == 0 {
                return Err(Error::Protocol(format_windows_error(
                    "failed to decrypt S/MIME message using Windows certificate store",
                    err,
                )));
            }
        }
        if out_len == 0 {
            return Err(Error::Protocol(format_windows_error(
                "failed to decrypt S/MIME message using Windows certificate store",
                last_error(),
            )));
        }
        let mut output = vec![0u8; out_len as usize];
        let mut written = out_len;
        if CryptDecryptMessage(
            &para,
            p7m_der.as_ptr(),
            input_len,
            output.as_mut_ptr(),
            &mut written,
            ptr::null_mut(),
        ) == 0
        {
            return Err(Error::Protocol(format_windows_error(
                "failed to decrypt S/MIME message using Windows certificate store",
                last_error(),
            )));
        }
        output.truncate(written as usize);
        Ok(output)
    }

    unsafe fn windows_sign(
        content: &[u8],
        account_email: &str,
        config: &SmimeConfig,
    ) -> Result<Vec<u8>> {
        let store = open_my_store()?;
        let signer = select_identity_context(store.0, account_email, config)?;
        let hash_algorithm = CRYPT_ALGORITHM_IDENTIFIER {
            pszObjId: szOID_NIST_sha256 as *mut u8,
            Parameters: CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: ptr::null_mut(),
            },
        };
        let intermediates = signer_chain_intermediates(signer.0).map_err(|message| {
            Error::Protocol(format!("Windows S/MIME signing failed: {message}"))
        })?;
        let mut msg_certs: Vec<*mut CERT_CONTEXT> = Vec::with_capacity(1 + intermediates.len());
        msg_certs.push(signer.0);
        for cert in &intermediates {
            msg_certs.push(cert.0);
        }
        let sign_para = CRYPT_SIGN_MESSAGE_PARA {
            cbSize: size_of::<CRYPT_SIGN_MESSAGE_PARA>() as u32,
            dwMsgEncodingType: X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            pSigningCert: signer.0,
            HashAlgorithm: hash_algorithm,
            pvHashAuxInfo: ptr::null_mut(),
            cMsgCert: msg_certs.len() as u32,
            rgpMsgCert: msg_certs.as_mut_ptr(),
            cMsgCrl: 0,
            rgpMsgCrl: ptr::null_mut(),
            cAuthAttr: 0,
            rgAuthAttr: ptr::null_mut(),
            cUnauthAttr: 0,
            rgUnauthAttr: ptr::null_mut(),
            dwFlags: 0,
            dwInnerContentType: 0,
        };
        let content_len = u32::try_from(content.len())
            .map_err(|_| Error::InvalidInput("S/MIME content is too large".to_string()))?;
        let content_ptr = content.as_ptr();
        let input = &content_ptr;
        let input_len = &content_len;
        let mut out_len = 0u32;
        let first = CryptSignMessage(
            &sign_para,
            0,
            1,
            input,
            input_len,
            ptr::null_mut(),
            &mut out_len,
        );
        if first == 0 {
            let err = last_error();
            if !is_more_data_error(err) || out_len == 0 {
                return Err(Error::Protocol(format_windows_error(
                    "Windows S/MIME signing failed",
                    err,
                )));
            }
        }
        if out_len == 0 {
            return Err(Error::Protocol(format_windows_error(
                "Windows S/MIME signing failed",
                last_error(),
            )));
        }
        let mut output = vec![0u8; out_len as usize];
        let mut written = out_len;
        if CryptSignMessage(
            &sign_para,
            0,
            1,
            input,
            input_len,
            output.as_mut_ptr(),
            &mut written,
        ) == 0
        {
            return Err(Error::Protocol(format_windows_error(
                "Windows S/MIME signing failed",
                last_error(),
            )));
        }
        output.truncate(written as usize);
        Ok(output)
    }

    unsafe fn windows_encrypt(content: &[u8], recipient_certs_der: &[Vec<u8>]) -> Result<Vec<u8>> {
        let mut recipients: Vec<CertContext> = Vec::with_capacity(recipient_certs_der.len());
        for (index, der) in recipient_certs_der.iter().enumerate() {
            let len = u32::try_from(der.len()).map_err(|_| {
                Error::InvalidInput(format!("recipient certificate #{index} is too large"))
            })?;
            let context = CertCreateCertificateContext(X509_ASN_ENCODING, der.as_ptr(), len);
            if context.is_null() {
                return Err(Error::InvalidInput(format!(
                    "recipient certificate #{index} is not a valid DER X.509 certificate: {}",
                    format_windows_error("Windows certificate parsing failed", last_error())
                )));
            }
            recipients.push(CertContext(context));
        }
        let recipient_ptrs: Vec<*const CERT_CONTEXT> = recipients
            .iter()
            .map(|recipient| recipient.0 as *const CERT_CONTEXT)
            .collect();
        let algorithm = CRYPT_ALGORITHM_IDENTIFIER {
            pszObjId: szOID_NIST_AES128_CBC as *mut u8,
            Parameters: CRYPT_INTEGER_BLOB {
                cbData: 0,
                pbData: ptr::null_mut(),
            },
        };
        let encrypt_para = CRYPT_ENCRYPT_MESSAGE_PARA {
            cbSize: size_of::<CRYPT_ENCRYPT_MESSAGE_PARA>() as u32,
            dwMsgEncodingType: X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            hCryptProv: 0,
            ContentEncryptionAlgorithm: algorithm,
            pvEncryptionAuxInfo: ptr::null_mut(),
            dwFlags: 0,
            dwInnerContentType: 0,
        };
        let content_len = u32::try_from(content.len())
            .map_err(|_| Error::InvalidInput("S/MIME content is too large".to_string()))?;
        let mut out_len = 0u32;
        let first = CryptEncryptMessage(
            &encrypt_para,
            recipient_ptrs.len() as u32,
            recipient_ptrs.as_ptr(),
            content.as_ptr(),
            content_len,
            ptr::null_mut(),
            &mut out_len,
        );
        if first == 0 {
            let err = last_error();
            if !is_more_data_error(err) || out_len == 0 {
                return Err(Error::Protocol(format_windows_error(
                    "Windows S/MIME encryption failed",
                    err,
                )));
            }
        }
        if out_len == 0 {
            return Err(Error::Protocol(format_windows_error(
                "Windows S/MIME encryption failed",
                last_error(),
            )));
        }
        let mut output = vec![0u8; out_len as usize];
        let mut written = out_len;
        if CryptEncryptMessage(
            &encrypt_para,
            recipient_ptrs.len() as u32,
            recipient_ptrs.as_ptr(),
            content.as_ptr(),
            content_len,
            output.as_mut_ptr(),
            &mut written,
        ) == 0
        {
            return Err(Error::Protocol(format_windows_error(
                "Windows S/MIME encryption failed",
                last_error(),
            )));
        }
        output.truncate(written as usize);
        Ok(output)
    }

    unsafe fn windows_verify_detached(
        sig_der: &[u8],
        content: &[u8],
    ) -> std::result::Result<DetachedVerificationOk, String> {
        let embedded_certs_der = match cms_signer_count_and_certs(sig_der, true) {
            Some((1, certs)) => certs,
            Some((count, _)) => {
                return Err(format!(
                    "Windows detached signature verification failed: expected exactly one signer, found {count}"
                ))
            }
            None => {
                return Err(
                    "Windows detached signature verification failed: could not decode CMS message"
                        .to_string(),
                )
            }
        };
        let para = CRYPT_VERIFY_MESSAGE_PARA {
            cbSize: size_of::<CRYPT_VERIFY_MESSAGE_PARA>() as u32,
            dwMsgAndCertEncodingType: X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            hCryptProv: 0,
            pfnGetSignerCertificate: None,
            pvGetArg: ptr::null_mut(),
        };
        let sig_len = u32::try_from(sig_der.len())
            .map_err(|_| "S/MIME signature is too large".to_string())?;
        let content_len = u32::try_from(content.len())
            .map_err(|_| "S/MIME signed content is too large".to_string())?;
        let content_ptr = content.as_ptr();
        let mut signer_cert: *mut CERT_CONTEXT = ptr::null_mut();
        let ok = CryptVerifyDetachedMessageSignature(
            &para,
            0,
            sig_der.as_ptr(),
            sig_len,
            1,
            &content_ptr,
            &content_len,
            &mut signer_cert,
        );
        if ok == 0 {
            let err = last_error();
            if !signer_cert.is_null() {
                CertFreeCertificateContext(signer_cert);
            }
            return Err(format_windows_error(
                "Windows detached signature verification failed",
                err,
            ));
        }
        if signer_cert.is_null() {
            return Err(
                "Windows detached signature verification returned no signer certificate"
                    .to_string(),
            );
        }
        let cert = CertContext(signer_cert);
        Ok(DetachedVerificationOk {
            signer_cert_der: cert_der(cert.0),
            embedded_certs_der,
            signer: signer_info_from_cert_context(cert.0),
        })
    }

    unsafe fn windows_verify_opaque(
        der: &[u8],
    ) -> std::result::Result<OpaqueVerificationOk, String> {
        let embedded_certs_der = match cms_signer_count_and_certs(der, false) {
            Some((1, certs)) => certs,
            Some((count, _)) => {
                return Err(format!(
                "Windows signature verification failed: expected exactly one signer, found {count}"
            ))
            }
            None => {
                return Err(
                    "Windows signature verification failed: could not decode CMS message"
                        .to_string(),
                )
            }
        };
        let para = CRYPT_VERIFY_MESSAGE_PARA {
            cbSize: size_of::<CRYPT_VERIFY_MESSAGE_PARA>() as u32,
            dwMsgAndCertEncodingType: X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
            hCryptProv: 0,
            pfnGetSignerCertificate: None,
            pvGetArg: ptr::null_mut(),
        };
        let der_len = u32::try_from(der.len())
            .map_err(|_| "S/MIME signed message is too large".to_string())?;
        let mut out_len = 0u32;
        let first = CryptVerifyMessageSignature(
            &para,
            0,
            der.as_ptr(),
            der_len,
            ptr::null_mut(),
            &mut out_len,
            ptr::null_mut(),
        );
        if first == 0 {
            let err = last_error();
            if !is_more_data_error(err) {
                return Err(format_windows_error(
                    "Windows signature verification failed",
                    err,
                ));
            }
        }
        let mut output = vec![0u8; out_len.max(1) as usize];
        let mut written = out_len;
        let mut signer_cert: *mut CERT_CONTEXT = ptr::null_mut();
        let ok = CryptVerifyMessageSignature(
            &para,
            0,
            der.as_ptr(),
            der_len,
            output.as_mut_ptr(),
            &mut written,
            &mut signer_cert,
        );
        if ok == 0 {
            let err = last_error();
            if !signer_cert.is_null() {
                CertFreeCertificateContext(signer_cert);
            }
            return Err(format_windows_error(
                "Windows signature verification failed",
                err,
            ));
        }
        if signer_cert.is_null() {
            return Err(
                "Windows signature verification returned no signer certificate".to_string(),
            );
        }
        output.truncate(written as usize);
        let cert = CertContext(signer_cert);
        Ok(OpaqueVerificationOk {
            content: output,
            signer_cert_der: cert_der(cert.0),
            embedded_certs_der,
            signer: signer_info_from_cert_context(cert.0),
        })
    }

    unsafe fn windows_validate_signer_chain(
        signer_cert_der: &[u8],
        embedded_certs_der: &[Vec<u8>],
        config: &SmimeConfig,
    ) -> std::result::Result<(), String> {
        let ca_file = config
            .ca_file
            .as_ref()
            .ok_or_else(|| "no [smime] ca_file configured".to_string())?;
        let pem = fs::read(ca_file).map_err(|err| {
            format!(
                "failed to read [smime] ca_file {}: {err}",
                ca_file.display()
            )
        })?;
        let certificates = crate::smime::pem_certificates_to_der(&pem)
            .map_err(|err| format!("invalid [smime] ca_file {}: {err}", ca_file.display()))?;
        if certificates.is_empty() {
            return Err(format!(
                "[smime] ca_file {} contains no certificates",
                ca_file.display()
            ));
        }
        let root_flags: Vec<bool> = certificates
            .iter()
            .map(|der| der_is_trusted_root_ca(der))
            .collect();
        if !root_flags.iter().any(|is_root| *is_root) {
            return Err(format!(
                "[smime] ca_file {} must contain at least one self-signed root CA certificate (CA:TRUE)",
                ca_file.display()
            ));
        }
        let root_store = open_memory_store().map_err(|err| err.to_string())?;
        let additional_store = open_memory_store().map_err(|err| err.to_string())?;
        for (index, (der, is_root)) in certificates.iter().zip(root_flags.iter()).enumerate() {
            let target = if *is_root {
                root_store.0
            } else {
                additional_store.0
            };
            let len = u32::try_from(der.len())
                .map_err(|_| format!("certificate #{index} from [smime] ca_file is too large"))?;
            let ok = CertAddEncodedCertificateToStore(
                target,
                X509_ASN_ENCODING,
                der.as_ptr(),
                len,
                CERT_STORE_ADD_ALWAYS,
                ptr::null_mut(),
            );
            if ok == 0 {
                return Err(format_windows_error(
                    &format!(
                        "failed to add certificate #{index} from [smime] ca_file to temporary store"
                    ),
                    last_error(),
                ));
            }
        }
        for der in embedded_certs_der {
            if der.as_slice() == signer_cert_der || der_is_trusted_root_ca(der) {
                continue;
            }
            let Ok(len) = u32::try_from(der.len()) else {
                continue;
            };
            // 内嵌中间证书仅放入附加 store，不能成为新的信任根。
            let _ = CertAddEncodedCertificateToStore(
                additional_store.0,
                X509_ASN_ENCODING,
                der.as_ptr(),
                len,
                CERT_STORE_ADD_ALWAYS,
                ptr::null_mut(),
            );
        }
        let signer_len = u32::try_from(signer_cert_der.len())
            .map_err(|_| "signer certificate is too large".to_string())?;
        let signer =
            CertCreateCertificateContext(X509_ASN_ENCODING, signer_cert_der.as_ptr(), signer_len);
        if signer.is_null() {
            return Err(format_windows_error(
                "failed to parse signer certificate for chain verification",
                last_error(),
            ));
        }
        let signer = CertContext(signer);
        if !cert_allows_email_protection(signer.0) {
            return Err(
                "certificate is not valid for the requested usage (emailProtection required)"
                    .to_string(),
            );
        }

        let mut engine_config: CERT_CHAIN_ENGINE_CONFIG = std::mem::zeroed();
        engine_config.cbSize = size_of::<CERT_CHAIN_ENGINE_CONFIG>() as u32;
        engine_config.hExclusiveRoot = root_store.0;
        let mut engine: HCERTCHAINENGINE = 0;
        if CertCreateCertificateChainEngine(&engine_config, &mut engine) == 0 {
            return Err(format_windows_error(
                "failed to create certificate chain engine",
                last_error(),
            ));
        }
        let engine = ChainEngine(engine);

        let mut usage_oids = [szOID_PKIX_KP_EMAIL_PROTECTION as *mut u8];
        let mut chain_para: CERT_CHAIN_PARA = std::mem::zeroed();
        chain_para.cbSize = size_of::<CERT_CHAIN_PARA>() as u32;
        chain_para.RequestedUsage.dwType = USAGE_MATCH_TYPE_AND;
        chain_para.RequestedUsage.Usage.cUsageIdentifier = 1;
        chain_para.RequestedUsage.Usage.rgpszUsageIdentifier = usage_oids.as_mut_ptr();
        let mut chain: *mut CERT_CHAIN_CONTEXT = ptr::null_mut();
        let flags = CERT_CHAIN_CACHE_END_CERT
            | CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE
            | CERT_CHAIN_DISABLE_AIA
            | CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL;
        if CertGetCertificateChain(
            engine.0,
            signer.0,
            ptr::null(),
            additional_store.0,
            &chain_para,
            flags,
            ptr::null(),
            &mut chain,
        ) == 0
        {
            return Err(format_windows_error(
                "certificate chain validation failed",
                last_error(),
            ));
        }
        if chain.is_null() {
            return Err("certificate chain validation returned no chain".to_string());
        }
        let chain = ChainContext(chain);

        let mut policy_para: CERT_CHAIN_POLICY_PARA = std::mem::zeroed();
        policy_para.cbSize = size_of::<CERT_CHAIN_POLICY_PARA>() as u32;
        let mut policy_status: CERT_CHAIN_POLICY_STATUS = std::mem::zeroed();
        policy_status.cbSize = size_of::<CERT_CHAIN_POLICY_STATUS>() as u32;
        let policy_ok = CertVerifyCertificateChainPolicy(
            CERT_CHAIN_POLICY_BASE,
            chain.0,
            &policy_para,
            &mut policy_status,
        );
        let trust_error = (*chain.0).TrustStatus.dwErrorStatus;
        if trust_error != 0 {
            return Err(describe_chain_error(trust_error));
        }
        if policy_status.dwError != 0 {
            return Err(describe_chain_error(policy_status.dwError));
        }
        if policy_ok == 0 {
            let err = last_error();
            return Err(if err != 0 {
                format_windows_error("certificate chain policy verification failed", err)
            } else {
                "certificate chain policy verification failed".to_string()
            });
        }
        Ok(())
    }

    unsafe fn windows_find_identity_cert_der(
        account_email: &str,
        config: &SmimeConfig,
    ) -> Result<Vec<u8>> {
        let store = open_my_store()?;
        let identity = select_identity_context(store.0, account_email, config)?;
        let der = cert_der(identity.0);
        if der.is_empty() {
            return Err(Error::Protocol(format!(
                "Windows certificate store identity for {account_email} has no encoded certificate"
            )));
        }
        Ok(der)
    }

    impl WindowsStoreBackend for WindowsCertStore {
        fn decrypt(&self, p7m_der: &[u8]) -> Result<Vec<u8>> {
            unsafe { windows_decrypt(p7m_der) }
        }

        fn sign(
            &self,
            content: &[u8],
            account_email: &str,
            config: &SmimeConfig,
        ) -> Result<Vec<u8>> {
            unsafe { windows_sign(content, account_email, config) }
        }

        fn encrypt(&self, content: &[u8], recipient_certs_der: &[Vec<u8>]) -> Result<Vec<u8>> {
            unsafe { windows_encrypt(content, recipient_certs_der) }
        }

        fn verify_detached_signature(
            &self,
            sig_der: &[u8],
            content: &[u8],
        ) -> std::result::Result<DetachedVerificationOk, String> {
            unsafe { windows_verify_detached(sig_der, content) }
        }

        fn verify_opaque_signature(
            &self,
            der: &[u8],
        ) -> std::result::Result<OpaqueVerificationOk, String> {
            unsafe { windows_verify_opaque(der) }
        }

        fn extract_signer_info(&self, sig_der: &[u8], detached: bool) -> Option<SignerInfo> {
            unsafe { extract_signer_info_native(sig_der, detached) }
        }

        fn validate_signer_chain(
            &self,
            signer_cert_der: &[u8],
            embedded_certs_der: &[Vec<u8>],
            config: &SmimeConfig,
        ) -> std::result::Result<(), String> {
            unsafe { windows_validate_signer_chain(signer_cert_der, embedded_certs_der, config) }
        }

        fn identity_cert_der(&self, account_email: &str, config: &SmimeConfig) -> Result<Vec<u8>> {
            unsafe { windows_find_identity_cert_der(account_email, config) }
        }
    }
}

#[cfg(windows)]
pub(crate) fn decrypt_p7m_native(p7m_der: &[u8]) -> Result<DecryptedSmime> {
    decrypt_with_backend(&windows_impl::WindowsCertStore, p7m_der)
}

#[cfg(windows)]
pub(crate) fn sign_native(
    content: &[u8],
    account_email: &str,
    config: &SmimeConfig,
) -> Result<Vec<u8>> {
    sign_with_backend(
        &windows_impl::WindowsCertStore,
        content,
        account_email,
        config,
    )
}

#[cfg(windows)]
pub(crate) fn encrypt_native(content: &[u8], recipient_certs_der: &[Vec<u8>]) -> Result<Vec<u8>> {
    encrypt_with_backend(
        &windows_impl::WindowsCertStore,
        content,
        recipient_certs_der,
    )
}

#[cfg(all(windows, test))]
pub(crate) fn verify_detached_native(
    sig_der: &[u8],
    candidates: &[Vec<u8>],
    config: &SmimeConfig,
) -> VerifyOutcome {
    verify_detached_with_backend(&windows_impl::WindowsCertStore, sig_der, candidates, config)
}

#[cfg(windows)]
pub(crate) fn verify_detached_slices_native(
    sig_der: &[u8],
    candidates: &[&[u8]],
    config: &SmimeConfig,
) -> VerifyOutcome {
    verify_detached_candidates_with_backend(
        &windows_impl::WindowsCertStore,
        sig_der,
        candidates,
        config,
    )
}

#[cfg(windows)]
pub(crate) fn verify_opaque_native(der: &[u8], config: &SmimeConfig) -> OpaqueVerify {
    verify_opaque_with_backend(&windows_impl::WindowsCertStore, der, config)
}

#[cfg(windows)]
pub(crate) fn identity_cert_der_native(
    account_email: &str,
    config: &SmimeConfig,
) -> Result<Vec<u8>> {
    identity_cert_der_with_backend(&windows_impl::WindowsCertStore, account_email, config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::ops::Deref;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// 失败/panic 安全的一次性临时目录清理。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "eas-cli-smime-win-{prefix}-{}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Deref for TempDir {
        type Target = Path;

        fn deref(&self) -> &Self::Target {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            match fs::remove_dir_all(&self.path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    if std::thread::panicking() {
                        eprintln!(
                            "warning: failed to remove temp dir {}: {err}",
                            self.path.display()
                        );
                    } else {
                        panic!("failed to remove temp dir {}: {err}", self.path.display());
                    }
                }
            }
        }
    }

    fn temp_dir(prefix: &str) -> TempDir {
        TempDir::new(prefix)
    }

    fn signer(email: &str) -> SignerInfo {
        SignerInfo {
            subject: Some(format!("CN=Test, E={email}")),
            issuer: Some("CN=Test CA".to_string()),
            email: Some(email.to_string()),
        }
    }

    fn candidate(
        thumbprint: &str,
        emails: &[&str],
        not_before: i64,
        not_after: i64,
        has_private_key: bool,
        allows_email_protection: bool,
    ) -> IdentityCandidate {
        IdentityCandidate {
            thumbprint: thumbprint.to_string(),
            emails: emails.iter().map(|email| email.to_string()).collect(),
            not_before,
            not_after,
            has_private_key,
            allows_email_protection,
        }
    }

    const TP1: &str = "1111111111111111111111111111111111111111";
    const TP2: &str = "2222222222222222222222222222222222222222";
    const TP3: &str = "3333333333333333333333333333333333333333";

    type DecryptFn = Box<dyn Fn(&[u8]) -> Result<Vec<u8>>>;
    type SignFn = Box<dyn Fn(&[u8], &str, &SmimeConfig) -> Result<Vec<u8>>>;
    type EncryptFn = Box<dyn Fn(&[u8], &[Vec<u8>]) -> Result<Vec<u8>>>;
    type VerifyDetachedFn =
        Box<dyn Fn(&[u8], &[u8]) -> std::result::Result<DetachedVerificationOk, String>>;
    type VerifyOpaqueFn = Box<dyn Fn(&[u8]) -> std::result::Result<OpaqueVerificationOk, String>>;
    type ChainFn = Box<dyn Fn(&[u8], &[Vec<u8>], &SmimeConfig) -> std::result::Result<(), String>>;
    type IdentityFn = Box<dyn Fn(&str, &SmimeConfig) -> Result<Vec<u8>>>;

    struct MockBackend {
        decrypt: DecryptFn,
        sign: SignFn,
        encrypt: EncryptFn,
        verify_detached: VerifyDetachedFn,
        verify_opaque: VerifyOpaqueFn,
        signer: Option<SignerInfo>,
        chain: ChainFn,
        identity: IdentityFn,
        sign_calls: RefCell<Vec<(String, String)>>,
    }

    impl MockBackend {
        fn valid() -> Self {
            Self {
                decrypt: Box::new(|_| Ok(b"decrypted".to_vec())),
                sign: Box::new(|content, _, _| Ok(content.to_vec())),
                encrypt: Box::new(|content, _| Ok(content.to_vec())),
                verify_detached: Box::new(|_, _| {
                    Ok(DetachedVerificationOk {
                        signer_cert_der: b"signer-cert".to_vec(),
                        embedded_certs_der: Vec::new(),
                        signer: Some(signer("alice@example.com")),
                    })
                }),
                verify_opaque: Box::new(|_| {
                    Ok(OpaqueVerificationOk {
                        content: b"opaque-content".to_vec(),
                        signer_cert_der: b"signer-cert".to_vec(),
                        embedded_certs_der: Vec::new(),
                        signer: Some(signer("alice@example.com")),
                    })
                }),
                signer: Some(signer("alice@example.com")),
                chain: Box::new(|_, _, _| Ok(())),
                identity: Box::new(|_, _| Ok(b"identity-cert".to_vec())),
                sign_calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl WindowsStoreBackend for MockBackend {
        fn decrypt(&self, p7m_der: &[u8]) -> Result<Vec<u8>> {
            (self.decrypt)(p7m_der)
        }

        fn sign(
            &self,
            content: &[u8],
            account_email: &str,
            config: &SmimeConfig,
        ) -> Result<Vec<u8>> {
            self.sign_calls.borrow_mut().push((
                account_email.to_string(),
                format!("{:?}", config.cert_thumbprint),
            ));
            (self.sign)(content, account_email, config)
        }

        fn encrypt(&self, content: &[u8], recipient_certs_der: &[Vec<u8>]) -> Result<Vec<u8>> {
            (self.encrypt)(content, recipient_certs_der)
        }

        fn verify_detached_signature(
            &self,
            sig_der: &[u8],
            content: &[u8],
        ) -> std::result::Result<DetachedVerificationOk, String> {
            (self.verify_detached)(sig_der, content)
        }

        fn verify_opaque_signature(
            &self,
            der: &[u8],
        ) -> std::result::Result<OpaqueVerificationOk, String> {
            (self.verify_opaque)(der)
        }

        fn extract_signer_info(&self, _sig_der: &[u8], _detached: bool) -> Option<SignerInfo> {
            self.signer.clone()
        }

        fn validate_signer_chain(
            &self,
            signer_cert_der: &[u8],
            embedded_certs_der: &[Vec<u8>],
            config: &SmimeConfig,
        ) -> std::result::Result<(), String> {
            (self.chain)(signer_cert_der, embedded_certs_der, config)
        }

        fn identity_cert_der(&self, account_email: &str, config: &SmimeConfig) -> Result<Vec<u8>> {
            (self.identity)(account_email, config)
        }
    }

    fn ca_config() -> (SmimeConfig, TempDir) {
        let dir = temp_dir("ca");
        let ca_file = dir.join("ca.pem");
        fs::write(
            &ca_file,
            b"-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n",
        )
        .expect("write mock ca file");
        (
            SmimeConfig {
                ca_file: Some(ca_file),
                ..SmimeConfig::default()
            },
            dir,
        )
    }

    #[test]
    fn normalize_thumbprint_accepts_case_and_separators_and_rejects_invalid() {
        let colon = "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd";
        assert_eq!(
            normalize_thumbprint(colon).as_deref(),
            Some("AABBCCDDEEFF00112233445566778899AABBCCDD")
        );
        assert_eq!(
            normalize_thumbprint("aa bb cc dd ee ff 00 11 22 33 44 55 66 77 88 99 aa bb cc dd")
                .as_deref(),
            Some("AABBCCDDEEFF00112233445566778899AABBCCDD")
        );
        assert!(normalize_thumbprint("").is_none());
        assert!(normalize_thumbprint("ABC").is_none());
        assert!(normalize_thumbprint(&"G".repeat(40)).is_none());
    }

    #[test]
    fn select_identity_filters_and_picks_newest_not_after() {
        let now = 1_700_000_000;
        let candidates = vec![
            candidate(
                TP1,
                &["alice@example.com"],
                now - 100,
                now + 100,
                false,
                true,
            ),
            candidate(
                TP2,
                &["alice@example.com"],
                now - 100,
                now + 200,
                true,
                false,
            ),
            candidate(
                TP3,
                &["alice@example.com"],
                now - 100,
                now + 300,
                true,
                true,
            ),
            candidate(
                "4444444444444444444444444444444444444444",
                &["alice@example.com"],
                now - 100,
                now + 400,
                true,
                true,
            ),
            candidate(
                "5555555555555555555555555555555555555555",
                &["bob@example.com"],
                now - 100,
                now + 500,
                true,
                true,
            ),
        ];
        let selected = select_identity(&candidates, "ALICE@example.com", None, now)
            .expect("newest valid identity");
        assert_eq!(
            selected.thumbprint,
            "4444444444444444444444444444444444444444"
        );
    }

    #[test]
    fn select_identity_rejects_expired_not_yet_valid_and_wrong_email() {
        let now = 1_700_000_000;
        let candidates = vec![
            candidate(TP1, &["alice@example.com"], now - 100, now - 1, true, true),
            candidate(TP2, &["alice@example.com"], now + 1, now + 100, true, true),
            candidate(TP3, &["bob@example.com"], now - 100, now + 100, true, true),
        ];
        let err = select_identity(&candidates, "alice@example.com", None, now).unwrap_err();
        assert!(matches!(err, IdentitySelectError::NoMatch { .. }));
        assert!(err.to_string().contains("cert_thumbprint"));
    }

    #[test]
    fn select_identity_tie_requires_thumbprint_and_lists_candidates() {
        let now = 1_700_000_000;
        let candidates = vec![
            candidate(TP1, &["alice@example.com"], now - 1, now + 100, true, true),
            candidate(TP2, &["alice@example.com"], now - 1, now + 100, true, true),
        ];
        let err = select_identity(&candidates, "alice@example.com", None, now).unwrap_err();
        match &err {
            IdentitySelectError::Ambiguous { thumbprints, .. } => {
                assert_eq!(thumbprints, &vec![TP1.to_string(), TP2.to_string()]);
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert!(err.to_string().contains("cert_thumbprint"));
    }

    #[test]
    fn select_identity_with_thumbprint_validates_selected_certificate() {
        let now = 1_700_000_000;
        let candidates = vec![
            candidate(TP1, &["alice@example.com"], now - 1, now + 100, true, true),
            candidate(TP2, &["alice@example.com"], now - 1, now + 200, true, true),
        ];
        let lower_colon = "11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11:11";
        let selected = select_identity(&candidates, "alice@example.com", Some(lower_colon), now)
            .expect("thumbprint selects older cert");
        assert_eq!(selected.thumbprint, TP1);

        let invalid =
            select_identity(&candidates, "alice@example.com", Some("not-a-hash"), now).unwrap_err();
        assert!(matches!(
            invalid,
            IdentitySelectError::InvalidThumbprint { .. }
        ));

        let missing =
            select_identity(&candidates, "alice@example.com", Some(TP3), now).unwrap_err();
        assert!(matches!(
            missing,
            IdentitySelectError::ThumbprintNotFound { .. }
        ));

        let expired_candidates = vec![candidate(
            TP3,
            &["alice@example.com"],
            now - 100,
            now - 1,
            true,
            true,
        )];
        let unusable =
            select_identity(&expired_candidates, "alice@example.com", Some(TP3), now).unwrap_err();
        assert!(matches!(
            unusable,
            IdentitySelectError::ThumbprintNotUsable { .. }
        ));
        assert!(unusable.to_string().contains("expired"));
    }

    #[test]
    fn windows_error_mapping_and_chain_error_formatting() {
        let bad_encode = format_windows_error("verify failed", 0x8009_2002);
        assert!(bad_encode.contains("could not be decoded"), "{bad_encode}");
        assert!(!bad_encode.contains("pfx_path"), "{bad_encode}");
        assert!(bad_encode.contains("0x80092002"), "{bad_encode}");

        let file_error = format_windows_error("verify failed", 0x8009_2003);
        assert!(file_error.contains("could not be read"), "{file_error}");

        let not_found = format_windows_error("decrypt failed", 0x8009_2004);
        assert!(not_found.contains("not found"), "{not_found}");
        assert!(not_found.contains("pfx_path"), "{not_found}");
        assert!(not_found.contains("0x80092004"), "{not_found}");

        let no_decrypt_cert = format_windows_error("decrypt failed", 0x8009_200C);
        assert!(
            no_decrypt_cert.contains("no certificate with a matching private key"),
            "{no_decrypt_cert}"
        );
        assert!(no_decrypt_cert.contains("pfx_path"), "{no_decrypt_cert}");
        assert!(no_decrypt_cert.contains("0x8009200C"), "{no_decrypt_cert}");

        let no_signer = format_windows_error("verify failed", 0x8009_200E);
        assert!(no_signer.contains("no signer information"), "{no_signer}");
        assert!(!no_signer.contains("pfx_path"), "{no_signer}");
        assert!(no_signer.contains("0x8009200E"), "{no_signer}");

        let no_key = format_windows_error("sign failed", 0x8009_000D);
        assert!(no_key.contains("no private key"), "{no_key}");
        assert!(!no_key.contains("pfx_path"), "{no_key}");

        let bad_keyset = format_windows_error("sign failed", 0x8009_0016);
        assert!(bad_keyset.contains("private key container"), "{bad_keyset}");
        assert!(bad_keyset.contains("pfx_path"), "{bad_keyset}");

        let logon = format_windows_error("open store", 1312);
        assert!(logon.contains("interactive desktop session"), "{logon}");
        let unknown = format_windows_error("boom", 0x1234_5678);
        assert_eq!(unknown, "boom: Windows error 0x12345678");

        let chain = describe_chain_error(0x20 | 0x1);
        assert!(chain.contains("untrusted root"), "{chain}");
        assert!(chain.contains("expired"), "{chain}");
        assert!(describe_chain_error(0x800B_0109).contains("untrusted root"));
    }

    #[test]
    fn decrypt_with_backend_sets_windows_backend_and_rejects_empty() {
        let backend = MockBackend::valid();
        let decrypted = decrypt_with_backend(&backend, b"p7m").expect("decrypt");
        assert_eq!(decrypted.bytes, b"decrypted");
        assert_eq!(decrypted.backend, SmimeBackend::WindowsStore);
        assert!(matches!(
            decrypt_with_backend(&backend, b"").unwrap_err(),
            Error::InvalidInput(_)
        ));

        let empty = MockBackend {
            decrypt: Box::new(|_| Ok(Vec::new())),
            ..MockBackend::valid()
        };
        assert!(matches!(
            decrypt_with_backend(&empty, b"p7m").unwrap_err(),
            Error::Protocol(_)
        ));
    }

    #[test]
    fn sign_and_encrypt_pipelines_validate_and_forward() {
        let backend = MockBackend::valid();
        let config = SmimeConfig {
            cert_thumbprint: Some(TP1.to_string()),
            ..SmimeConfig::default()
        };
        let signed =
            sign_with_backend(&backend, b"content", "alice@example.com", &config).expect("sign");
        assert_eq!(signed, b"content");
        assert_eq!(backend.sign_calls.borrow().len(), 1);

        let identity = identity_cert_der_with_backend(&backend, "alice@example.com", &config)
            .expect("identity certificate");
        assert_eq!(identity, b"identity-cert");
        let empty_identity = MockBackend {
            identity: Box::new(|_, _| Ok(Vec::new())),
            ..MockBackend::valid()
        };
        assert!(matches!(
            identity_cert_der_with_backend(&empty_identity, "alice@example.com", &config)
                .unwrap_err(),
            Error::Protocol(_)
        ));

        let encrypted = encrypt_with_backend(
            &backend,
            b"secret",
            &[b"cert-a".to_vec(), b"cert-b".to_vec()],
        )
        .expect("encrypt");
        assert_eq!(encrypted, b"secret");
        assert!(matches!(
            encrypt_with_backend(&backend, b"secret", &[]).unwrap_err(),
            Error::InvalidInput(_)
        ));
        assert!(matches!(
            encrypt_with_backend(&backend, b"secret", &[Vec::new()]).unwrap_err(),
            Error::InvalidInput(_)
        ));

        let empty = MockBackend {
            sign: Box::new(|_, _, _| Ok(Vec::new())),
            encrypt: Box::new(|_, _| Ok(Vec::new())),
            ..MockBackend::valid()
        };
        assert!(matches!(
            sign_with_backend(&empty, b"x", "alice@example.com", &SmimeConfig::default())
                .unwrap_err(),
            Error::Protocol(_)
        ));
        assert!(matches!(
            encrypt_with_backend(&empty, b"x", &[b"cert".to_vec()]).unwrap_err(),
            Error::Protocol(_)
        ));
    }

    #[test]
    fn verify_detached_falls_through_candidates_and_sets_warnings() {
        let backend = MockBackend {
            verify_detached: Box::new(|_sig, content| match content {
                b"good" => Ok(DetachedVerificationOk {
                    signer_cert_der: b"cert".to_vec(),
                    embedded_certs_der: Vec::new(),
                    signer: Some(signer("alice@example.com")),
                }),
                _ => Err("bad signature".to_string()),
            }),
            ..MockBackend::valid()
        };
        let outcome = verify_detached_with_backend(
            &backend,
            b"sig",
            &[b"bad".to_vec(), b"good".to_vec()],
            &SmimeConfig::default(),
        );
        assert_eq!(outcome.status, SmimeVerifyStatus::Valid);
        assert_eq!(
            outcome.warning.as_deref(),
            Some("certificate chain was not verified (no [smime] ca_file configured)")
        );
        assert_eq!(
            outcome.signer.as_ref().and_then(|s| s.email.as_deref()),
            Some("alice@example.com")
        );

        let all_bad = verify_detached_with_backend(
            &backend,
            b"sig",
            &[b"bad".to_vec()],
            &SmimeConfig::default(),
        );
        assert_eq!(all_bad.status, SmimeVerifyStatus::Invalid);
        assert!(all_bad
            .error
            .as_deref()
            .unwrap_or("")
            .contains("detached signature verification failed"));

        let no_content =
            verify_detached_with_backend(&backend, b"sig", &[], &SmimeConfig::default());
        assert_eq!(no_content.status, SmimeVerifyStatus::Unverified);
        assert!(no_content.warning.is_some());
        assert!(no_content.signer.is_some());

        let (config, dir) = ca_config();
        let missing_ca = verify_detached_with_backend(
            &backend,
            b"sig",
            &[b"good".to_vec()],
            &SmimeConfig {
                ca_file: Some(dir.join("missing.pem")),
                ..SmimeConfig::default()
            },
        );
        assert_eq!(missing_ca.status, SmimeVerifyStatus::Unverified);
        assert!(missing_ca
            .error
            .as_deref()
            .unwrap_or("")
            .contains("ca_file not found"));

        let chain_fail = MockBackend {
            chain: Box::new(|_, _, _| Err("untrusted root".to_string())),
            ..MockBackend::valid()
        };
        let failed =
            verify_detached_with_backend(&chain_fail, b"sig", &[b"good".to_vec()], &config);
        assert_eq!(failed.status, SmimeVerifyStatus::Invalid);
        assert!(failed
            .error
            .as_deref()
            .unwrap_or("")
            .contains("certificate chain verification failed"));

        let valid = verify_detached_with_backend(&backend, b"sig", &[b"good".to_vec()], &config);
        assert_eq!(valid.status, SmimeVerifyStatus::Valid);
        assert!(valid.warning.is_none());
    }

    #[test]
    fn verify_opaque_handles_chain_failure_and_preserves_content() {
        let (config, dir) = ca_config();
        let chain_fail = MockBackend {
            chain: Box::new(|_, _, _| Err("untrusted root".to_string())),
            ..MockBackend::valid()
        };
        let failed = verify_opaque_with_backend(&chain_fail, b"der", &config);
        assert_eq!(failed.outcome.status, SmimeVerifyStatus::Invalid);
        assert_eq!(failed.content.as_deref(), Some(&b"opaque-content"[..]));
        assert_eq!(
            failed.outcome.warning.as_deref(),
            Some("signed content extracted with -noverify; certificate chain verification failed")
        );
        assert!(failed
            .outcome
            .error
            .as_deref()
            .unwrap_or("")
            .contains("certificate chain verification failed"));

        let valid = verify_opaque_with_backend(&MockBackend::valid(), b"der", &config);
        assert_eq!(valid.outcome.status, SmimeVerifyStatus::Valid);
        assert!(valid.outcome.warning.is_none());
        assert_eq!(valid.content.as_deref(), Some(&b"opaque-content"[..]));

        let no_ca =
            verify_opaque_with_backend(&MockBackend::valid(), b"der", &SmimeConfig::default());
        assert_eq!(no_ca.outcome.status, SmimeVerifyStatus::Valid);
        assert!(no_ca.outcome.warning.is_some());

        let bad_sig = MockBackend {
            verify_opaque: Box::new(|_| Err("bad signature".to_string())),
            ..MockBackend::valid()
        };
        let bad = verify_opaque_with_backend(&bad_sig, b"der", &SmimeConfig::default());
        assert_eq!(bad.outcome.status, SmimeVerifyStatus::Invalid);
        assert!(bad.content.is_none());
        assert!(bad
            .outcome
            .error
            .as_deref()
            .unwrap_or("")
            .contains("signature verification failed"));

        let missing_ca = verify_opaque_with_backend(
            &MockBackend::valid(),
            b"der",
            &SmimeConfig {
                ca_file: Some(dir.join("missing.pem")),
                ..SmimeConfig::default()
            },
        );
        assert_eq!(missing_ca.outcome.status, SmimeVerifyStatus::Unverified);
        assert!(missing_ca.content.is_none());
    }

    #[cfg(all(test, windows))]
    mod windows_runtime_tests {
        use super::*;
        use std::path::{Path, PathBuf};
        use std::process::Command;

        fn openssl_available() -> bool {
            Command::new("openssl")
                .env("OPENSSL_CONF", "NUL")
                .arg("version")
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
        }

        fn run_openssl(args: &[String]) -> Vec<u8> {
            let output = Command::new("openssl")
                .env("OPENSSL_CONF", "NUL")
                .args(args)
                .output()
                .expect("spawn openssl");
            assert!(
                output.status.success(),
                "openssl {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            output.stdout
        }

        fn path_str(path: &Path) -> String {
            path.to_str().expect("utf-8 path").to_string()
        }

        struct TestPki {
            dir: TempDir,
            ca_cert: PathBuf,
            leaf_cert: PathBuf,
            leaf_key: PathBuf,
            leaf_cert_der: Vec<u8>,
        }

        fn make_test_pki(prefix: &str, email: &str) -> TestPki {
            make_test_pki_days(prefix, email, "2")
        }

        fn make_test_pki_days(prefix: &str, email: &str, days: &str) -> TestPki {
            make_test_pki_days_with_eku(prefix, email, days, "emailProtection")
        }

        fn make_test_pki_days_with_eku(
            prefix: &str,
            email: &str,
            days: &str,
            eku: &str,
        ) -> TestPki {
            let dir = temp_dir(prefix);
            let ca_key = dir.join("ca.key");
            let ca_cert = dir.join("ca.pem");
            let leaf_key = dir.join("leaf.key");
            let leaf_csr = dir.join("leaf.csr");
            let leaf_cert = dir.join("leaf.pem");
            let ext = dir.join("leaf.ext");

            run_openssl(&[
                "req".into(),
                "-x509".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&ca_key),
                "-out".into(),
                path_str(&ca_cert),
                "-days".into(),
                "2".into(),
                "-subj".into(),
                "/CN=EAS Runtime Test CA".into(),
                "-addext".into(),
                "basicConstraints=critical,CA:TRUE".into(),
                "-addext".into(),
                "keyUsage=critical,keyCertSign,cRLSign".into(),
                "-addext".into(),
                "subjectKeyIdentifier=hash".into(),
            ]);
            run_openssl(&[
                "req".into(),
                "-new".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&leaf_key),
                "-out".into(),
                path_str(&leaf_csr),
                "-subj".into(),
                format!("/CN=EAS Runtime S/MIME/emailAddress={email}"),
            ]);
            let eku_line = if eku.is_empty() {
                String::new()
            } else {
                format!("extendedKeyUsage={eku}\n")
            };
            fs::write(
                &ext,
                format!(
                    "basicConstraints=critical,CA:FALSE\n\
                 keyUsage=critical,digitalSignature,keyEncipherment\n\
                 {eku_line}\
                 subjectAltName=email:{email}\n\
                 subjectKeyIdentifier=hash\n\
                 authorityKeyIdentifier=keyid,issuer\n"
                ),
            )
            .expect("write ext");
            run_openssl(&[
                "x509".into(),
                "-req".into(),
                "-in".into(),
                path_str(&leaf_csr),
                "-CA".into(),
                path_str(&ca_cert),
                "-CAkey".into(),
                path_str(&ca_key),
                "-CAcreateserial".into(),
                "-out".into(),
                path_str(&leaf_cert),
                "-days".into(),
                days.into(),
                "-extfile".into(),
                path_str(&ext),
            ]);
            let leaf_cert_der = run_openssl(&[
                "x509".into(),
                "-in".into(),
                path_str(&leaf_cert),
                "-outform".into(),
                "DER".into(),
            ]);
            TestPki {
                dir,
                ca_cert,
                leaf_cert,
                leaf_key,
                leaf_cert_der,
            }
        }

        struct ThreeLevelPki {
            dir: TempDir,
            root_cert: PathBuf,
            inter_cert: PathBuf,
            leaf_cert: PathBuf,
            leaf_key: PathBuf,
        }

        fn make_three_level_pki(prefix: &str, email: &str, eku: &str) -> ThreeLevelPki {
            let dir = temp_dir(prefix);
            let root_key = dir.join("root.key");
            let root_cert = dir.join("root.pem");
            let inter_key = dir.join("inter.key");
            let inter_csr = dir.join("inter.csr");
            let inter_cert = dir.join("inter.pem");
            let inter_ext = dir.join("inter.ext");
            let leaf_key = dir.join("leaf.key");
            let leaf_csr = dir.join("leaf.csr");
            let leaf_cert = dir.join("leaf.pem");
            let leaf_ext = dir.join("leaf.ext");

            run_openssl(&[
                "req".into(),
                "-x509".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&root_key),
                "-out".into(),
                path_str(&root_cert),
                "-days".into(),
                "2".into(),
                "-subj".into(),
                "/CN=EAS Runtime Test Root CA".into(),
                "-addext".into(),
                "basicConstraints=critical,CA:TRUE,pathlen:1".into(),
                "-addext".into(),
                "keyUsage=critical,keyCertSign,cRLSign".into(),
                "-addext".into(),
                "subjectKeyIdentifier=hash".into(),
            ]);
            run_openssl(&[
                "req".into(),
                "-new".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&inter_key),
                "-out".into(),
                path_str(&inter_csr),
                "-subj".into(),
                "/CN=EAS Runtime Test Intermediate CA".into(),
            ]);
            fs::write(
                &inter_ext,
                "basicConstraints=critical,CA:TRUE,pathlen:0\n\
                 keyUsage=critical,keyCertSign,cRLSign\n\
                 subjectKeyIdentifier=hash\n\
                 authorityKeyIdentifier=keyid,issuer\n",
            )
            .expect("write inter ext");
            run_openssl(&[
                "x509".into(),
                "-req".into(),
                "-in".into(),
                path_str(&inter_csr),
                "-CA".into(),
                path_str(&root_cert),
                "-CAkey".into(),
                path_str(&root_key),
                "-CAcreateserial".into(),
                "-out".into(),
                path_str(&inter_cert),
                "-days".into(),
                "2".into(),
                "-extfile".into(),
                path_str(&inter_ext),
            ]);
            run_openssl(&[
                "req".into(),
                "-new".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&leaf_key),
                "-out".into(),
                path_str(&leaf_csr),
                "-subj".into(),
                format!("/CN=EAS Runtime S/MIME/emailAddress={email}"),
            ]);
            let eku_line = if eku.is_empty() {
                String::new()
            } else {
                format!("extendedKeyUsage={eku}\n")
            };
            fs::write(
                &leaf_ext,
                format!(
                    "basicConstraints=critical,CA:FALSE\n\
                 keyUsage=critical,digitalSignature,keyEncipherment\n\
                 {eku_line}\
                 subjectAltName=email:{email}\n\
                 subjectKeyIdentifier=hash\n\
                 authorityKeyIdentifier=keyid,issuer\n"
                ),
            )
            .expect("write leaf ext");
            run_openssl(&[
                "x509".into(),
                "-req".into(),
                "-in".into(),
                path_str(&leaf_csr),
                "-CA".into(),
                path_str(&inter_cert),
                "-CAkey".into(),
                path_str(&inter_key),
                "-CAcreateserial".into(),
                "-out".into(),
                path_str(&leaf_cert),
                "-days".into(),
                "2".into(),
                "-extfile".into(),
                path_str(&leaf_ext),
            ]);
            ThreeLevelPki {
                dir,
                root_cert,
                inter_cert,
                leaf_cert,
                leaf_key,
            }
        }

        fn run_powershell_script(script: &str) -> std::io::Result<std::process::Output> {
            Command::new("powershell")
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    script,
                ])
                .output()
        }

        fn export_test_pfx(pki: &TestPki) -> PathBuf {
            let pfx = pki.dir.join("leaf.p12");
            run_openssl(&[
                "pkcs12".into(),
                "-export".into(),
                "-out".into(),
                path_str(&pfx),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-in".into(),
                path_str(&pki.leaf_cert),
                "-passout".into(),
                "pass:test".into(),
                "-keypbe".into(),
                "PBE-SHA1-3DES".into(),
                "-certpbe".into(),
                "PBE-SHA1-3DES".into(),
                "-macalg".into(),
                "sha1".into(),
            ]);
            pfx
        }

        fn cert_thumbprint_for(cert_path: &Path) -> String {
            let output = run_openssl(&[
                "x509".into(),
                "-in".into(),
                path_str(cert_path),
                "-noout".into(),
                "-fingerprint".into(),
                "-sha1".into(),
            ]);
            let text = String::from_utf8(output).expect("utf-8 fingerprint");
            text.trim()
                .rsplit('=')
                .next()
                .expect("fingerprint value")
                .replace(':', "")
                .to_ascii_uppercase()
        }

        fn test_cert_thumbprint(pki: &TestPki) -> String {
            cert_thumbprint_for(&pki.leaf_cert)
        }

        fn export_leaf_only_pfx(pki: &ThreeLevelPki) -> PathBuf {
            let pfx = pki.dir.join("leaf-only.p12");
            run_openssl(&[
                "pkcs12".into(),
                "-export".into(),
                "-out".into(),
                path_str(&pfx),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-in".into(),
                path_str(&pki.leaf_cert),
                "-passout".into(),
                "pass:test".into(),
                "-keypbe".into(),
                "PBE-SHA1-3DES".into(),
                "-certpbe".into(),
                "PBE-SHA1-3DES".into(),
                "-macalg".into(),
                "sha1".into(),
            ]);
            pfx
        }

        fn export_pfx_with_chain(pki: &ThreeLevelPki) -> PathBuf {
            let pfx = pki.dir.join("leaf.p12");
            run_openssl(&[
                "pkcs12".into(),
                "-export".into(),
                "-out".into(),
                path_str(&pfx),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-in".into(),
                path_str(&pki.leaf_cert),
                "-certfile".into(),
                path_str(&pki.inter_cert),
                "-passout".into(),
                "pass:test".into(),
                "-keypbe".into(),
                "PBE-SHA1-3DES".into(),
                "-certpbe".into(),
                "PBE-SHA1-3DES".into(),
                "-macalg".into(),
                "sha1".into(),
            ]);
            pfx
        }

        fn import_pfx_into_store(pfx: &Path) {
            let output = Command::new("certutil")
                .args([
                    "-user",
                    "-importpfx",
                    "-p",
                    "test",
                    "-f",
                    path_str(pfx).as_str(),
                ])
                .output()
                .expect("spawn certutil");
            assert!(
                output.status.success(),
                "certutil importpfx failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fn add_cert_to_root_store(cert_path: &Path) {
            let output = Command::new("certutil")
                .args([
                    "-user",
                    "-addstore",
                    "-f",
                    "Root",
                    path_str(cert_path).as_str(),
                ])
                .output()
                .expect("spawn certutil");
            assert!(
                output.status.success(),
                "certutil addstore Root failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fn list_private_key_files() -> std::result::Result<Vec<String>, String> {
            let script = r#"$ErrorActionPreference = 'Stop'
$roots = @("$env:APPDATA\Microsoft\Crypto\RSA", "$env:APPDATA\Microsoft\Crypto\Keys")
foreach ($root in $roots) {
  if (Test-Path -LiteralPath $root) {
    Get-ChildItem -LiteralPath $root -Recurse -File -Force | ForEach-Object { Write-Output $_.FullName }
  }
}
"#;
            let output = run_powershell_script(script)
                .map_err(|err| format!("failed to list private key container files: {err}"))?;
            if !output.status.success() {
                return Err(format!(
                    "failed to list private key container files (status={:?}, stderr={})",
                    output.status.code(),
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
            Ok(String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_string)
                .collect())
        }

        /// 导入证书库前创建；Drop 时清理证书/私钥并验证测试指纹在 My/CA/Root 中均已消失、
        /// 未残留本次新增的私钥容器文件。
        struct StoreIdentityGuard {
            my_thumbprints: Vec<String>,
            other_thumbprints: Vec<String>,
            existing_key_files: Vec<String>,
        }

        impl StoreIdentityGuard {
            fn new(my_thumbprints: Vec<String>, other_thumbprints: Vec<String>) -> Self {
                let existing_key_files =
                    list_private_key_files().expect("snapshot private key container files");
                Self {
                    my_thumbprints,
                    other_thumbprints,
                    existing_key_files,
                }
            }

            fn cleanup_script(&self) -> String {
                let mut commands: Vec<String> = vec!["$ErrorActionPreference = 'Stop'".to_string()];
                for thumbprint in &self.my_thumbprints {
                    commands.push(format!(
                        "$p='Cert:\\CurrentUser\\My\\{thumbprint}'; if (Test-Path -LiteralPath $p) {{ Remove-Item -LiteralPath $p -DeleteKey -Force }}"
                    ));
                }
                for thumbprint in &self.other_thumbprints {
                    for store in ["CA", "Root"] {
                        commands.push(format!(
                            "$p='Cert:\\CurrentUser\\{store}\\{thumbprint}'; if (Test-Path -LiteralPath $p) {{ Remove-Item -LiteralPath $p -Force }}"
                        ));
                    }
                }
                for thumbprint in &self.my_thumbprints {
                    commands.push(format!(
                        "if (Test-Path -LiteralPath 'Cert:\\CurrentUser\\My\\{thumbprint}') {{ exit 21 }}"
                    ));
                }
                for thumbprint in &self.other_thumbprints {
                    for store in ["CA", "Root"] {
                        commands.push(format!(
                            "if (Test-Path -LiteralPath 'Cert:\\CurrentUser\\{store}\\{thumbprint}') {{ exit 22 }}"
                        ));
                    }
                }
                commands.push("exit 0".to_string());
                commands.join("; ")
            }

            fn certutil_fallback_cleanup(&self) {
                for thumbprint in &self.my_thumbprints {
                    let _ = Command::new("certutil")
                        .args(["-user", "-delstore", "My", thumbprint.as_str()])
                        .status();
                }
                for thumbprint in &self.other_thumbprints {
                    for store in ["CA", "Root"] {
                        let _ = Command::new("certutil")
                            .args(["-user", "-delstore", store, thumbprint.as_str()])
                            .status();
                    }
                }
            }

            fn cleanup(&self) -> std::result::Result<(), String> {
                let script = self.cleanup_script();
                let initial_cleanup_ok = match run_powershell_script(&script) {
                    Ok(output) if output.status.success() => true,
                    Ok(output) => {
                        eprintln!(
                            "warning: PowerShell store cleanup exited {:?}: stdout={} stderr={}",
                            output.status.code(),
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr)
                        );
                        false
                    }
                    Err(err) => {
                        eprintln!("warning: failed to run PowerShell store cleanup: {err}");
                        false
                    }
                };
                if !initial_cleanup_ok {
                    self.certutil_fallback_cleanup();
                }
                // 无论首次清理是否成功，都重新执行验证脚本并检查私钥容器残留。
                match run_powershell_script(&script) {
                    Ok(output) if output.status.success() => {}
                    Ok(output) => {
                        return Err(format!(
                            "certificate store cleanup verification failed (status={:?}, stdout={}, stderr={})",
                            output.status.code(),
                            String::from_utf8_lossy(&output.stdout),
                            String::from_utf8_lossy(&output.stderr)
                        ))
                    }
                    Err(err) => {
                        return Err(format!(
                            "failed to run certificate store cleanup verification: {err}"
                        ))
                    }
                }
                let current_key_files = list_private_key_files()?;
                let leaked: Vec<&String> = current_key_files
                    .iter()
                    .filter(|path| !self.existing_key_files.iter().any(|old| old == *path))
                    .collect();
                if !leaked.is_empty() {
                    return Err(format!(
                        "private key container files were not cleaned up: {}",
                        leaked
                            .iter()
                            .map(|path| path.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                Ok(())
            }
        }

        impl Drop for StoreIdentityGuard {
            fn drop(&mut self) {
                if let Err(message) = self.cleanup() {
                    if std::thread::panicking() {
                        eprintln!("warning: {message}");
                    } else {
                        panic!("{message}");
                    }
                }
            }
        }

        fn config_with_ca(ca_file: Option<PathBuf>) -> SmimeConfig {
            SmimeConfig {
                ca_file,
                ..SmimeConfig::default()
            }
        }

        #[test]
        fn native_encrypt_roundtrips_with_openssl_and_rejects_bad_recipient() {
            if !openssl_available() {
                eprintln!("skipping: openssl is unavailable");
                return;
            }
            let pki = make_test_pki("encrypt", "eas-runtime-encrypt@example.com");
            let plaintext =
                b"Content-Type: text/plain; charset=utf-8\r\n\r\nNative AES-CBC body\r\n";
            let encrypted = encrypt_native(plaintext, std::slice::from_ref(&pki.leaf_cert_der))
                .expect("native encrypt should succeed");
            assert!(!encrypted.is_empty());

            let enc_path = pki.dir.join("encrypted.der");
            let plain_path = pki.dir.join("plaintext.bin");
            fs::write(&enc_path, &encrypted).expect("write encrypted");
            run_openssl(&[
                "cms".into(),
                "-decrypt".into(),
                "-binary".into(),
                "-inform".into(),
                "DER".into(),
                "-in".into(),
                path_str(&enc_path),
                "-recip".into(),
                path_str(&pki.leaf_cert),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-out".into(),
                path_str(&plain_path),
            ]);
            assert_eq!(fs::read(&plain_path).expect("read plaintext"), plaintext);

            let err = encrypt_native(plaintext, &[b"not-a-der-cert".to_vec()])
                .expect_err("invalid recipient DER must fail");
            assert!(matches!(err, Error::InvalidInput(_)), "err={err:?}");
            assert!(err.to_string().contains("not a valid DER X.509"));
        }

        #[test]
        fn native_verify_handles_detached_and_opaque_signatures_and_chain_failures() {
            if !openssl_available() {
                eprintln!("skipping: openssl is unavailable");
                return;
            }
            let pki = make_test_pki("verify", "eas-runtime-verify@example.com");
            let content = b"Content-Type: text/plain; charset=utf-8\r\n\r\nNative verify body\r\n";
            let content_path = pki.dir.join("content.bin");
            fs::write(&content_path, content).expect("write content");

            let detached_path = pki.dir.join("detached.der");
            run_openssl(&[
                "cms".into(),
                "-sign".into(),
                "-binary".into(),
                "-md".into(),
                "sha256".into(),
                "-in".into(),
                path_str(&content_path),
                "-signer".into(),
                path_str(&pki.leaf_cert),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-outform".into(),
                "DER".into(),
                "-out".into(),
                path_str(&detached_path),
            ]);
            let detached = fs::read(&detached_path).expect("read detached signature");
            let candidates = vec![content.to_vec()];

            let without_ca = verify_detached_native(&detached, &candidates, &config_with_ca(None));
            assert_eq!(without_ca.status, SmimeVerifyStatus::Valid);
            assert_eq!(
                without_ca
                    .signer
                    .as_ref()
                    .and_then(|signer| signer.email.as_deref()),
                Some("eas-runtime-verify@example.com")
            );
            assert!(without_ca
                .warning
                .as_deref()
                .unwrap_or("")
                .contains("certificate chain was not verified"));

            let with_ca = verify_detached_native(
                &detached,
                &candidates,
                &config_with_ca(Some(pki.ca_cert.clone())),
            );
            assert_eq!(with_ca.status, SmimeVerifyStatus::Valid);
            assert!(with_ca.warning.is_none(), "warning={:?}", with_ca.warning);
            assert!(with_ca.error.is_none(), "error={:?}", with_ca.error);

            let tampered = verify_detached_native(
                &detached,
                &[b"tampered content".to_vec()],
                &config_with_ca(None),
            );
            assert_eq!(tampered.status, SmimeVerifyStatus::Invalid);
            assert!(tampered.error.is_some());

            let malformed_detached = verify_detached_native(
                b"not-a-cms-signed-data",
                &candidates,
                &config_with_ca(None),
            );
            assert_eq!(malformed_detached.status, SmimeVerifyStatus::Invalid);
            let malformed_error = malformed_detached.error.as_deref().unwrap_or("");
            assert!(
                malformed_error.contains("could not decode CMS message"),
                "error={malformed_error}"
            );
            let malformed_opaque =
                verify_opaque_native(b"not-a-cms-signed-data", &config_with_ca(None));
            assert_eq!(malformed_opaque.outcome.status, SmimeVerifyStatus::Invalid);
            let malformed_error = malformed_opaque.outcome.error.as_deref().unwrap_or("");
            assert!(
                malformed_error.contains("could not decode CMS message"),
                "error={malformed_error}"
            );

            let opaque_path = pki.dir.join("opaque.der");
            run_openssl(&[
                "cms".into(),
                "-sign".into(),
                "-binary".into(),
                "-nodetach".into(),
                "-md".into(),
                "sha256".into(),
                "-in".into(),
                path_str(&content_path),
                "-signer".into(),
                path_str(&pki.leaf_cert),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-outform".into(),
                "DER".into(),
                "-out".into(),
                path_str(&opaque_path),
            ]);
            let opaque = fs::read(&opaque_path).expect("read opaque signature");

            let opaque_no_ca = verify_opaque_native(&opaque, &config_with_ca(None));
            assert_eq!(opaque_no_ca.outcome.status, SmimeVerifyStatus::Valid);
            assert_eq!(opaque_no_ca.content.as_deref(), Some(&content[..]));
            assert_eq!(
                opaque_no_ca
                    .outcome
                    .signer
                    .as_ref()
                    .and_then(|signer| signer.email.as_deref()),
                Some("eas-runtime-verify@example.com")
            );
            assert!(opaque_no_ca
                .outcome
                .warning
                .as_deref()
                .unwrap_or("")
                .contains("certificate chain was not verified"));

            let opaque_with_ca =
                verify_opaque_native(&opaque, &config_with_ca(Some(pki.ca_cert.clone())));
            assert_eq!(opaque_with_ca.outcome.status, SmimeVerifyStatus::Valid);
            assert_eq!(opaque_with_ca.content.as_deref(), Some(&content[..]));
            assert!(opaque_with_ca.outcome.warning.is_none());
            assert!(opaque_with_ca.outcome.error.is_none());

            let other_dir = temp_dir("otherca");
            let other_ca = other_dir.join("other-ca.pem");
            run_openssl(&[
                "req".into(),
                "-x509".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&other_dir.join("other-ca.key")),
                "-out".into(),
                path_str(&other_ca),
                "-days".into(),
                "2".into(),
                "-subj".into(),
                "/CN=EAS Other CA".into(),
                "-addext".into(),
                "basicConstraints=critical,CA:TRUE".into(),
                "-addext".into(),
                "keyUsage=critical,keyCertSign,cRLSign".into(),
            ]);
            let wrong_ca = verify_opaque_native(&opaque, &config_with_ca(Some(other_ca.clone())));
            assert_eq!(wrong_ca.outcome.status, SmimeVerifyStatus::Invalid);
            assert_eq!(wrong_ca.content.as_deref(), Some(&content[..]));
            assert!(wrong_ca
                .outcome
                .warning
                .as_deref()
                .unwrap_or("")
                .contains("certificate chain verification failed"));
            assert!(wrong_ca
                .outcome
                .error
                .as_deref()
                .unwrap_or("")
                .contains("certificate chain verification failed"));
        }

        #[test]
        fn native_verify_uses_embedded_intermediate_and_requires_email_protection() {
            if !openssl_available() {
                eprintln!("skipping: openssl is unavailable");
                return;
            }
            let pki =
                make_three_level_pki("chain3", "eas-runtime-chain@example.com", "emailProtection");
            let content =
                b"Content-Type: text/plain; charset=utf-8\r\n\r\nThree level chain body\r\n";
            let content_path = pki.dir.join("content.bin");
            fs::write(&content_path, content).expect("write content");

            let opaque_path = pki.dir.join("opaque.der");
            run_openssl(&[
                "cms".into(),
                "-sign".into(),
                "-binary".into(),
                "-nodetach".into(),
                "-md".into(),
                "sha256".into(),
                "-in".into(),
                path_str(&content_path),
                "-signer".into(),
                path_str(&pki.leaf_cert),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-certfile".into(),
                path_str(&pki.inter_cert),
                "-outform".into(),
                "DER".into(),
                "-out".into(),
                path_str(&opaque_path),
            ]);
            let opaque = fs::read(&opaque_path).expect("read opaque");
            let verified =
                verify_opaque_native(&opaque, &config_with_ca(Some(pki.root_cert.clone())));
            assert_eq!(
                verified.outcome.status,
                SmimeVerifyStatus::Valid,
                "error={:?}",
                verified.outcome.error
            );
            assert_eq!(verified.content.as_deref(), Some(&content[..]));
            assert!(verified.outcome.warning.is_none());
            assert!(verified.outcome.error.is_none());

            let detached_path = pki.dir.join("detached.der");
            run_openssl(&[
                "cms".into(),
                "-sign".into(),
                "-binary".into(),
                "-md".into(),
                "sha256".into(),
                "-in".into(),
                path_str(&content_path),
                "-signer".into(),
                path_str(&pki.leaf_cert),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-certfile".into(),
                path_str(&pki.inter_cert),
                "-outform".into(),
                "DER".into(),
                "-out".into(),
                path_str(&detached_path),
            ]);
            let detached = fs::read(&detached_path).expect("read detached");
            let verified_detached = verify_detached_native(
                &detached,
                &[content.to_vec()],
                &config_with_ca(Some(pki.root_cert.clone())),
            );
            assert_eq!(
                verified_detached.status,
                SmimeVerifyStatus::Valid,
                "error={:?}",
                verified_detached.error
            );
            assert!(verified_detached.warning.is_none());

            let wrong_eku = make_test_pki_days_with_eku(
                "wrongeku",
                "eas-runtime-eku@example.com",
                "2",
                "serverAuth",
            );
            let wrong_path = wrong_eku.dir.join("opaque.der");
            run_openssl(&[
                "cms".into(),
                "-sign".into(),
                "-binary".into(),
                "-nodetach".into(),
                "-md".into(),
                "sha256".into(),
                "-in".into(),
                path_str(&content_path),
                "-signer".into(),
                path_str(&wrong_eku.leaf_cert),
                "-inkey".into(),
                path_str(&wrong_eku.leaf_key),
                "-outform".into(),
                "DER".into(),
                "-out".into(),
                path_str(&wrong_path),
            ]);
            let wrong_bytes = fs::read(&wrong_path).expect("read wrong eku signature");
            let rejected = verify_opaque_native(
                &wrong_bytes,
                &config_with_ca(Some(wrong_eku.ca_cert.clone())),
            );
            assert_eq!(rejected.outcome.status, SmimeVerifyStatus::Invalid);
            assert_eq!(rejected.content.as_deref(), Some(&content[..]));
            let error = rejected.outcome.error.as_deref().unwrap_or("");
            assert!(
                error.contains("emailProtection")
                    || error.contains("not valid for the requested usage"),
                "error={error}"
            );

            // 无 EKU 的叶证书按 RFC 5280 视为不限用途，应通过 emailProtection 校验。
            let no_eku =
                make_test_pki_days_with_eku("noeku", "eas-runtime-noeku@example.com", "2", "");
            let no_eku_path = no_eku.dir.join("opaque.der");
            run_openssl(&[
                "cms".into(),
                "-sign".into(),
                "-binary".into(),
                "-nodetach".into(),
                "-md".into(),
                "sha256".into(),
                "-in".into(),
                path_str(&content_path),
                "-signer".into(),
                path_str(&no_eku.leaf_cert),
                "-inkey".into(),
                path_str(&no_eku.leaf_key),
                "-outform".into(),
                "DER".into(),
                "-out".into(),
                path_str(&no_eku_path),
            ]);
            let no_eku_bytes = fs::read(&no_eku_path).expect("read no-eku signature");
            let accepted =
                verify_opaque_native(&no_eku_bytes, &config_with_ca(Some(no_eku.ca_cert.clone())));
            assert_eq!(
                accepted.outcome.status,
                SmimeVerifyStatus::Valid,
                "error={:?}",
                accepted.outcome.error
            );
            assert_eq!(accepted.content.as_deref(), Some(&content[..]));
        }

        #[test]
        fn native_verify_ca_file_requires_valid_self_signed_root_ca() {
            if !openssl_available() {
                eprintln!("skipping: openssl is unavailable");
                return;
            }
            let pki = make_three_level_pki(
                "rootcheck",
                "eas-runtime-rootcheck@example.com",
                "emailProtection",
            );
            let content =
                b"Content-Type: text/plain; charset=utf-8\r\n\r\nRoot classification body\r\n";
            let content_path = pki.dir.join("content.bin");
            fs::write(&content_path, content).expect("write content");
            let opaque_path = pki.dir.join("opaque.der");
            run_openssl(&[
                "cms".into(),
                "-sign".into(),
                "-binary".into(),
                "-nodetach".into(),
                "-md".into(),
                "sha256".into(),
                "-in".into(),
                path_str(&content_path),
                "-signer".into(),
                path_str(&pki.leaf_cert),
                "-inkey".into(),
                path_str(&pki.leaf_key),
                "-certfile".into(),
                path_str(&pki.inter_cert),
                "-outform".into(),
                "DER".into(),
                "-out".into(),
                path_str(&opaque_path),
            ]);
            let opaque = fs::read(&opaque_path).expect("read opaque");

            // 只配置中间 CA：不得把中间 CA 提升为排他信任根。
            let inter_only =
                verify_opaque_native(&opaque, &config_with_ca(Some(pki.inter_cert.clone())));
            assert_eq!(inter_only.outcome.status, SmimeVerifyStatus::Invalid);
            let error = inter_only.outcome.error.as_deref().unwrap_or("");
            assert!(error.contains("self-signed root CA"), "error={error}");

            let extra_dir = temp_dir("rootcheck-extra");
            // Subject == Issuer 但由另一把密钥签发（交叉签名/非自签）。
            let signer_key = extra_dir.join("cross-signer.key");
            let signer_cert = extra_dir.join("cross-signer.pem");
            run_openssl(&[
                "req".into(),
                "-x509".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&signer_key),
                "-out".into(),
                path_str(&signer_cert),
                "-days".into(),
                "2".into(),
                "-subj".into(),
                "/CN=EAS Runtime Cross Root".into(),
                "-addext".into(),
                "basicConstraints=critical,CA:TRUE".into(),
                "-addext".into(),
                "keyUsage=critical,keyCertSign,cRLSign".into(),
            ]);
            let subject_key = extra_dir.join("cross-subject.key");
            let subject_csr = extra_dir.join("cross-subject.csr");
            run_openssl(&[
                "req".into(),
                "-new".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&subject_key),
                "-out".into(),
                path_str(&subject_csr),
                "-subj".into(),
                "/CN=EAS Runtime Cross Root".into(),
            ]);
            let cross_ext = extra_dir.join("cross.ext");
            fs::write(
                &cross_ext,
                "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n",
            )
            .expect("write cross ext");
            let cross_cert = extra_dir.join("cross-subject.pem");
            run_openssl(&[
                "x509".into(),
                "-req".into(),
                "-in".into(),
                path_str(&subject_csr),
                "-CA".into(),
                path_str(&signer_cert),
                "-CAkey".into(),
                path_str(&signer_key),
                "-CAcreateserial".into(),
                "-out".into(),
                path_str(&cross_cert),
                "-days".into(),
                "2".into(),
                "-extfile".into(),
                path_str(&cross_ext),
            ]);
            let cross = verify_opaque_native(&opaque, &config_with_ca(Some(cross_cert)));
            assert_eq!(cross.outcome.status, SmimeVerifyStatus::Invalid);
            let error = cross.outcome.error.as_deref().unwrap_or("");
            assert!(error.contains("self-signed root CA"), "error={error}");

            // 有效自签但 CA:FALSE 的证书同样不能作为信任根。
            let self_leaf_key = extra_dir.join("self-leaf.key");
            let self_leaf_cert = extra_dir.join("self-leaf.pem");
            run_openssl(&[
                "req".into(),
                "-x509".into(),
                "-newkey".into(),
                "rsa:2048".into(),
                "-nodes".into(),
                "-keyout".into(),
                path_str(&self_leaf_key),
                "-out".into(),
                path_str(&self_leaf_cert),
                "-days".into(),
                "2".into(),
                "-subj".into(),
                "/CN=EAS Runtime Self Leaf".into(),
                "-addext".into(),
                "basicConstraints=critical,CA:FALSE".into(),
                "-addext".into(),
                "keyUsage=critical,digitalSignature".into(),
            ]);
            let non_ca = verify_opaque_native(&opaque, &config_with_ca(Some(self_leaf_cert)));
            assert_eq!(non_ca.outcome.status, SmimeVerifyStatus::Invalid);
            let error = non_ca.outcome.error.as_deref().unwrap_or("");
            assert!(error.contains("self-signed root CA"), "error={error}");
        }

        #[test]
        fn native_decrypt_and_sign_error_paths_use_windows_store() {
            let config = config_with_ca(None);
            let err = decrypt_p7m_native(b"not-a-valid-enveloped-data-der")
                .expect_err("malformed p7m must fail");
            let message = err.to_string();
            assert!(
                message
                    .contains("failed to decrypt S/MIME message using Windows certificate store"),
                "err={err}"
            );

            let account = format!(
                "eas-no-such-identity-{}@example.invalid",
                std::process::id()
            );
            let err = sign_native(b"body", &account, &config).expect_err("no identity must fail");
            assert!(matches!(err, Error::Config(_)), "err={err:?}");
            assert!(
                err.to_string().contains("no usable S/MIME identity"),
                "err={err}"
            );
            assert!(err.to_string().contains("CurrentUser\\My"), "err={err}");
        }

        #[test]
        fn native_identity_lookup_uses_current_user_my_store_errors() {
            if std::env::var_os("EAS_TEST_WINDOWS_CERT_STORE").is_none() {
                eprintln!(
                "skipping: set EAS_TEST_WINDOWS_CERT_STORE=1 to exercise CurrentUser\\My identity lookup"
            );
                return;
            }
            let account = format!(
                "eas-no-such-identity-{}@example.invalid",
                std::process::id()
            );
            let err = identity_cert_der_native(&account, &config_with_ca(None))
                .expect_err("unknown account must not match an identity");
            assert!(matches!(err, Error::Config(_)), "err={err:?}");
            let message = err.to_string();
            assert!(message.contains("no usable S/MIME identity"), "err={err}");
            assert!(message.contains("CurrentUser\\My"), "err={err}");

            let invalid = SmimeConfig {
                cert_thumbprint: Some("not-a-thumbprint".to_string()),
                ..SmimeConfig::default()
            };
            let err = identity_cert_der_native(&account, &invalid)
                .expect_err("invalid thumbprint must fail");
            assert!(err.to_string().contains("not a valid SHA-1"), "err={err}");

            let missing = SmimeConfig {
                cert_thumbprint: Some("AB".repeat(20)),
                ..SmimeConfig::default()
            };
            let err = identity_cert_der_native(&account, &missing)
                .expect_err("missing thumbprint must fail");
            let message = err.to_string();
            assert!(
                message.contains("no certificate with thumbprint"),
                "err={err}"
            );
            assert!(message.contains("CurrentUser\\My"), "err={err}");
        }

        #[test]
        fn interactive_store_identity_sign_decrypt_roundtrip_when_enabled() {
            if std::env::var_os("EAS_TEST_WINDOWS_INTERACTIVE").is_none() {
                eprintln!(
                    "skipping: set EAS_TEST_WINDOWS_INTERACTIVE=1 in an interactive desktop session"
                );
                return;
            }
            if !openssl_available() {
                eprintln!("skipping: openssl is unavailable");
                return;
            }
            let email = format!("eas-win-e2e-{}@example.com", std::process::id());
            let pki_old = make_test_pki_days("interactive-a", &email, "1");
            let pki_new = make_test_pki_days("interactive-b", &email, "2");
            let thumb_old = test_cert_thumbprint(&pki_old);
            let thumb_new = test_cert_thumbprint(&pki_new);
            let root_thumb_old = cert_thumbprint_for(&pki_old.ca_cert);
            let root_thumb_new = cert_thumbprint_for(&pki_new.ca_cert);
            let _guard_old = StoreIdentityGuard::new(vec![thumb_old.clone()], vec![root_thumb_old]);
            import_pfx_into_store(&export_test_pfx(&pki_old));
            add_cert_to_root_store(&pki_old.ca_cert);
            let _guard_new = StoreIdentityGuard::new(vec![thumb_new.clone()], vec![root_thumb_new]);
            import_pfx_into_store(&export_test_pfx(&pki_new));
            add_cert_to_root_store(&pki_new.ca_cert);

            let default_cfg = SmimeConfig::default();
            let picked = identity_cert_der_native(&email, &default_cfg)
                .expect("default identity lookup should pick newest matching certificate");
            assert_eq!(
                picked, pki_new.leaf_cert_der,
                "default selection must pick the newer certificate (thumbprint {thumb_new})"
            );

            let old_cfg = SmimeConfig {
                cert_thumbprint: Some(thumb_old.clone()),
                ..SmimeConfig::default()
            };
            let picked_old = identity_cert_der_native(&email, &old_cfg)
                .expect("thumbprint-selected identity lookup should succeed");
            assert_eq!(
                picked_old, pki_old.leaf_cert_der,
                "cert_thumbprint must select the older matching certificate (thumbprint {thumb_old})"
            );

            let content =
                b"Content-Type: text/plain; charset=utf-8\r\n\r\nWindows store interactive body\r\n";
            let signed =
                sign_native(content, &email, &old_cfg).expect("native sign should succeed");
            let signed_path = pki_old.dir.join("signed.der");
            let verified_path = pki_old.dir.join("verified.bin");
            fs::write(&signed_path, &signed).expect("write signed");
            run_openssl(&[
                "cms".into(),
                "-verify".into(),
                "-binary".into(),
                "-inform".into(),
                "DER".into(),
                "-in".into(),
                path_str(&signed_path),
                "-CAfile".into(),
                path_str(&pki_old.ca_cert),
                "-out".into(),
                path_str(&verified_path),
            ]);
            assert_eq!(
                fs::read(&verified_path).expect("read openssl verified content"),
                content
            );

            let native_verify =
                verify_opaque_native(&signed, &config_with_ca(Some(pki_old.ca_cert.clone())));
            assert_eq!(native_verify.outcome.status, SmimeVerifyStatus::Valid);
            assert!(
                native_verify.outcome.warning.is_none(),
                "warning={:?}",
                native_verify.outcome.warning
            );
            assert!(native_verify.outcome.error.is_none());
            assert_eq!(native_verify.content.as_deref(), Some(&content[..]));
            assert_eq!(
                native_verify
                    .outcome
                    .signer
                    .as_ref()
                    .and_then(|signer| signer.email.as_deref()),
                Some(email.as_str())
            );

            let native_encrypted =
                encrypt_native(content, std::slice::from_ref(&pki_new.leaf_cert_der))
                    .expect("native encrypt should succeed");
            let native_decrypted =
                decrypt_p7m_native(&native_encrypted).expect("native decrypt should succeed");
            assert_eq!(native_decrypted.bytes, content);
            assert_eq!(native_decrypted.backend, SmimeBackend::WindowsStore);

            let content_path = pki_new.dir.join("content.bin");
            let openssl_encrypted_path = pki_new.dir.join("openssl-encrypted.der");
            fs::write(&content_path, content).expect("write content");
            run_openssl(&[
                "cms".into(),
                "-encrypt".into(),
                "-binary".into(),
                "-aes-128-cbc".into(),
                "-in".into(),
                path_str(&content_path),
                "-out".into(),
                path_str(&openssl_encrypted_path),
                "-outform".into(),
                "DER".into(),
                path_str(&pki_new.leaf_cert),
            ]);
            let openssl_encrypted =
                fs::read(&openssl_encrypted_path).expect("read openssl encrypted");
            let openssl_decrypted = decrypt_p7m_native(&openssl_encrypted)
                .expect("native decrypt of openssl envelope should succeed");
            assert_eq!(openssl_decrypted.bytes, content);
            assert_eq!(openssl_decrypted.backend, SmimeBackend::WindowsStore);
        }

        #[test]
        fn interactive_sign_embeds_intermediate_certificate_when_enabled() {
            if std::env::var_os("EAS_TEST_WINDOWS_INTERACTIVE").is_none() {
                eprintln!(
                    "skipping: set EAS_TEST_WINDOWS_INTERACTIVE=1 in an interactive desktop session"
                );
                return;
            }
            if !openssl_available() {
                eprintln!("skipping: openssl is unavailable");
                return;
            }
            let email = format!("eas-win-chain-{}@example.com", std::process::id());
            let pki = make_three_level_pki("interactive-chain", &email, "emailProtection");
            let leaf_thumb = cert_thumbprint_for(&pki.leaf_cert);
            let inter_thumb = cert_thumbprint_for(&pki.inter_cert);
            let root_thumb = cert_thumbprint_for(&pki.root_cert);
            let _guard =
                StoreIdentityGuard::new(vec![leaf_thumb.clone()], vec![inter_thumb, root_thumb]);
            import_pfx_into_store(&export_pfx_with_chain(&pki));
            add_cert_to_root_store(&pki.root_cert);
            let config = SmimeConfig {
                cert_thumbprint: Some(leaf_thumb),
                ..SmimeConfig::default()
            };
            let content =
                b"Content-Type: text/plain; charset=utf-8\r\n\r\nChain embedding body\r\n";
            let signed =
                sign_native(content, &email, &config).expect("native chain signing should succeed");
            let signed_path = pki.dir.join("signed.der");
            let verified_path = pki.dir.join("verified.bin");
            fs::write(&signed_path, &signed).expect("write signed");
            // 只提供根证书；中间证书必须由 Windows 签名输出内嵌，否则 OpenSSL 无法建链。
            run_openssl(&[
                "cms".into(),
                "-verify".into(),
                "-binary".into(),
                "-inform".into(),
                "DER".into(),
                "-in".into(),
                path_str(&signed_path),
                "-CAfile".into(),
                path_str(&pki.root_cert),
                "-out".into(),
                path_str(&verified_path),
            ]);
            assert_eq!(
                fs::read(&verified_path).expect("read openssl verified content"),
                content
            );
        }

        #[test]
        fn interactive_sign_fails_closed_when_intermediate_is_missing() {
            if std::env::var_os("EAS_TEST_WINDOWS_INTERACTIVE").is_none() {
                eprintln!(
                    "skipping: set EAS_TEST_WINDOWS_INTERACTIVE=1 in an interactive desktop session"
                );
                return;
            }
            if !openssl_available() {
                eprintln!("skipping: openssl is unavailable");
                return;
            }
            let email = format!("eas-win-missing-chain-{}@example.com", std::process::id());
            let pki = make_three_level_pki("interactive-missing-chain", &email, "emailProtection");
            let leaf_thumb = cert_thumbprint_for(&pki.leaf_cert);
            let _guard = StoreIdentityGuard::new(vec![leaf_thumb.clone()], Vec::new());
            import_pfx_into_store(&export_leaf_only_pfx(&pki));
            let config = SmimeConfig {
                cert_thumbprint: Some(leaf_thumb),
                ..SmimeConfig::default()
            };
            let err = sign_native(b"body", &email, &config)
                .expect_err("signing with an incomplete chain must fail");
            assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
            let message = err.to_string();
            assert!(
                message.contains("Windows S/MIME signing failed"),
                "err={message}"
            );
            assert!(message.contains("chain"), "err={message}");
        }
    }
}
