//! 收件人证书查找/校验/缓存（P8b）。
//!
//! 流程（DESIGN.md §8.2）：
//! 1. 归一化地址（trim + 小写去重，保持原顺序）；
//! 2. 先查本地 `cert_cache`（`CacheFirst` 模式）：缓存里的证书同样要通过有效期 /
//!    EKU / KeyUsage / email 校验，只有校验通过才使用；同一地址多张有效证书取
//!    **notAfter 最晚** 的一张（并列时取 notBefore 较晚者，再按 SHA-256 指纹字典序稳定选择）；
//! 3. 缓存没有有效证书的地址合并为**一次** `ResolveRecipients`（幂等 `post`，每个地址
//!    独立 `<To>`）；解析响应后逐张校验，合格则写入 `cert_cache(source='gal')`；
//! 4. 仍缺证书的地址进入 `missing`（附可读原因：无响应 / 无证书 / 校验失败原因）；
//! 5. 可选兜底：`apply_own_pfx_fallback` 在自身邮箱缺失且配置了 `[smime] pfx_path`
//!    时从 pfx 提取 signer 证书作为自身证书（`source="pfx"`，不写缓存）。
//!
//! 证书元数据通过 `openssl x509` 子进程解析（`CommandRunner` 可注入 mock），
//! DER 通过 stdin 传给子进程，不落临时文件。

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};

use crate::config::SmimeConfig;
use crate::eas::resolve::{self, ResolveResponse};
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::smime::{self, CommandOutput, CommandRunner, OPENSSL_TIMEOUT};
use crate::store::{CertCacheMeta, Store};

/// GAL 证书来源标记（写入 `cert_cache.source`）。
pub const SOURCE_GAL: &str = "gal";
/// 自身 pfx 兜底来源标记（不写缓存，只用于本次查找结果）。
pub const SOURCE_PFX: &str = "pfx";
/// 自身 Windows 证书库兜底来源标记（不写缓存，只用于本次查找结果）。
#[cfg(windows)]
pub const SOURCE_WINDOWS_STORE: &str = "windows_store";
/// 向 GAL 请求的每个收件人最大证书数。
pub const MAX_GAL_CERTIFICATES: u32 = resolve::DEFAULT_MAX_CERTIFICATES;

/// 从 X.509 证书提取的元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertificateInfo {
    pub subject: String,
    pub issuer: String,
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
    /// 证书内所有 email 地址（subject emailAddress + SAN rfc822Name，去重，保留原始大小写）。
    pub emails: Vec<String>,
    /// 归一化后的 EKU 列表（小写字母数字，如 `emailprotection`）。
    pub extended_key_usages: Vec<String>,
    /// 归一化后的 KeyUsage 列表（小写字母数字，如 `keyencipherment`）。
    pub key_usages: Vec<String>,
    /// SHA-256 指纹（openssl 格式，大写十六进制、冒号分隔）。
    pub fingerprint_sha256: String,
}

/// 一张候选证书（DER + 解析后的元数据 + 可选来源）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertCandidate {
    pub der: Vec<u8>,
    pub info: CertificateInfo,
    pub source: Option<String>,
}

/// 证书来源偏好。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertSourcePreference {
    /// 先用有效的缓存；缺失的地址再查 GAL。
    CacheFirst,
    /// 忽略缓存，强制重新查 GAL 并更新缓存（`certs --refresh`）。
    RefreshGal,
}

/// 查找到的有效收件人证书。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecipientCert {
    pub email: String,
    pub cert_der: Vec<u8>,
    pub subject: String,
    pub issuer: String,
    pub not_before: DateTime<Utc>,
    pub not_after: DateTime<Utc>,
    pub fingerprint_sha256: String,
    pub source: String,
}

/// 缺失证书的地址与原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingCert {
    pub email: String,
    pub reason: String,
}

/// 证书查找结果：`requested` 为归一化后的输入顺序；`found`/`missing` 按该顺序排列。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CertLookupOutcome {
    pub requested: Vec<String>,
    pub found: Vec<RecipientCert>,
    pub missing: Vec<MissingCert>,
}

/// ISO-8601 UTC 秒精度（`2026-12-22T08:00:00Z`）。
pub fn format_utc(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// 解析 openssl `-startdate`/`-enddate` 输出（如 `Dec 21 23:29:05 2026 GMT`）。
pub fn parse_openssl_gmt_time(raw: &str) -> std::result::Result<DateTime<Utc>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty openssl date".to_string());
    }
    let without_zone = trimmed
        .strip_suffix("GMT")
        .or_else(|| trimmed.strip_suffix("UTC"))
        .unwrap_or(trimmed)
        .trim();
    let tokens: Vec<&str> = without_zone.split_whitespace().collect();
    if tokens.len() != 4 {
        return Err(format!("unrecognized openssl date: {raw:?}"));
    }
    let normalized = tokens.join(" ");
    let mut last_err = None;
    for format in ["%b %d %H:%M:%S %Y", "%b %e %H:%M:%S %Y"] {
        match NaiveDateTime::parse_from_str(&normalized, format) {
            Ok(naive) => return Ok(naive.and_utc()),
            Err(err) => last_err = Some(err),
        }
    }
    Err(format!(
        "unrecognized openssl date {raw:?}: {}",
        last_err.map(|err| err.to_string()).unwrap_or_default()
    ))
}

fn normalize_extension_token(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// 解析 `openssl x509` 的元数据输出（纯函数，便于单测）。
///
/// `metadata_stdout` 来自
/// `openssl x509 -inform DER -noout -subject -issuer -startdate -enddate -fingerprint -sha256 -nameopt RFC2253 -ext extendedKeyUsage,keyUsage`；
/// `emails_stdout` 来自 `openssl x509 -inform DER -noout -email`。
pub fn parse_x509_metadata(metadata_stdout: &str, emails_stdout: &str) -> Result<CertificateInfo> {
    let mut subject = None;
    let mut issuer = None;
    let mut not_before_raw = None;
    let mut not_after_raw = None;
    let mut fingerprint = None;
    let mut extended_key_usages = Vec::new();
    let mut key_usages = Vec::new();

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Eku,
        KeyUsage,
        Other,
    }
    let mut section = Section::None;

    for raw_line in metadata_stdout.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if let Some(value) = line.strip_prefix("subject=") {
            subject = Some(value.trim().to_string());
            section = Section::None;
            continue;
        }
        if let Some(value) = line.strip_prefix("issuer=") {
            issuer = Some(value.trim().to_string());
            section = Section::None;
            continue;
        }
        if let Some(value) = line.strip_prefix("notBefore=") {
            not_before_raw = Some(value.trim().to_string());
            section = Section::None;
            continue;
        }
        if let Some(value) = line.strip_prefix("notAfter=") {
            not_after_raw = Some(value.trim().to_string());
            section = Section::None;
            continue;
        }
        if let Some(index) = line.find("Fingerprint=") {
            let prefix = line[..index].trim().to_ascii_lowercase();
            if prefix.is_empty() || prefix == "sha256" {
                fingerprint = Some(line[index + "Fingerprint=".len()..].trim().to_string());
                section = Section::None;
                continue;
            }
        }
        if trimmed.starts_with("X509v3 Extended Key Usage:")
            || trimmed.starts_with("Extended Key Usage:")
        {
            section = Section::Eku;
            continue;
        }
        if trimmed.starts_with("X509v3 Key Usage:") || trimmed.starts_with("Key Usage:") {
            section = Section::KeyUsage;
            continue;
        }
        if trimmed.starts_with("X509v3 ") && trimmed.ends_with(':') {
            section = Section::Other;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            let tokens = match section {
                Section::Eku => &mut extended_key_usages,
                Section::KeyUsage => &mut key_usages,
                Section::None | Section::Other => continue,
            };
            for part in trimmed.split(',') {
                let token = normalize_extension_token(part);
                if !token.is_empty() && !tokens.contains(&token) {
                    tokens.push(token);
                }
            }
        }
    }

    let subject = subject
        .ok_or_else(|| Error::Protocol("openssl x509 output missing subject".to_string()))?;
    let issuer =
        issuer.ok_or_else(|| Error::Protocol("openssl x509 output missing issuer".to_string()))?;
    let not_before = parse_openssl_gmt_time(
        not_before_raw
            .as_deref()
            .ok_or_else(|| Error::Protocol("openssl x509 output missing notBefore".to_string()))?,
    )
    .map_err(Error::Protocol)?;
    let not_after = parse_openssl_gmt_time(
        not_after_raw
            .as_deref()
            .ok_or_else(|| Error::Protocol("openssl x509 output missing notAfter".to_string()))?,
    )
    .map_err(Error::Protocol)?;
    let fingerprint_sha256 = fingerprint
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            Error::Protocol("openssl x509 output missing SHA-256 fingerprint".to_string())
        })?;

    let mut emails = Vec::new();
    let mut seen = HashSet::new();
    for line in emails_stdout.lines() {
        let email = line.trim();
        if email.is_empty() {
            continue;
        }
        if seen.insert(email.to_ascii_lowercase()) {
            emails.push(email.to_string());
        }
    }

    Ok(CertificateInfo {
        subject,
        issuer,
        not_before,
        not_after,
        emails,
        extended_key_usages,
        key_usages,
        fingerprint_sha256,
    })
}

fn failure_detail(output: &CommandOutput) -> String {
    let diag = smime::sanitize_diagnostic(&output.stderr, &[]);
    if diag.is_empty() {
        match output.status {
            Some(code) => format!("exit status {code}"),
            None => "terminated by signal".to_string(),
        }
    } else {
        diag
    }
}

/// 用 `openssl x509` 解析单张 DER 证书（DER 经 stdin 传入，不落临时文件）。
pub fn parse_certificate_der(der: &[u8], runner: &dyn CommandRunner) -> Result<CertificateInfo> {
    if der.is_empty() {
        return Err(Error::Protocol("certificate data is empty".to_string()));
    }
    // Windows 上 OpenSSL 从 stdin 读取 DER 会因控制台文本模式丢字节；
    // 统一转成 PEM 文本再传给 stdin，两平台行为一致。
    let pem = crate::smime::der_to_pem_certificate(der);
    let metadata_args: Vec<String> = [
        "x509",
        "-inform",
        "PEM",
        "-noout",
        "-subject",
        "-issuer",
        "-startdate",
        "-enddate",
        "-fingerprint",
        "-sha256",
        "-nameopt",
        "RFC2253",
        "-ext",
        "extendedKeyUsage,keyUsage",
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect();
    let metadata = runner.run(
        "openssl",
        &metadata_args,
        &[],
        Some(pem.as_bytes()),
        OPENSSL_TIMEOUT,
    )?;
    if !metadata.success {
        return Err(Error::Protocol(format!(
            "openssl x509 parse failed: {}",
            failure_detail(&metadata)
        )));
    }
    let email_args: Vec<String> = ["x509", "-inform", "PEM", "-noout", "-email"]
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    let email_output = runner.run(
        "openssl",
        &email_args,
        &[],
        Some(pem.as_bytes()),
        OPENSSL_TIMEOUT,
    )?;
    if !email_output.success {
        return Err(Error::Protocol(format!(
            "openssl x509 email extraction failed: {}",
            failure_detail(&email_output)
        )));
    }
    parse_x509_metadata(
        &String::from_utf8_lossy(&metadata.stdout),
        &String::from_utf8_lossy(&email_output.stdout),
    )
}

/// 校验证书是否可用于给 `email` 加密；失败返回可读原因。
///
/// 规则：`not_before <= now < not_after`；EKU 含 `emailProtection`；KeyUsage 至少包含
/// 一种加密用途（RSA `Key Encipherment` / ECDH `Key Agreement` / `Data Encipherment`）；
/// 证书 email（subject emailAddress 或 SAN rfc822Name）与目标地址大小写不敏感一致。
pub fn validate_certificate(
    info: &CertificateInfo,
    email: &str,
    now: DateTime<Utc>,
) -> std::result::Result<(), String> {
    if now < info.not_before {
        return Err(format!(
            "certificate is not yet valid (notBefore {})",
            format_utc(info.not_before)
        ));
    }
    if now >= info.not_after {
        return Err(format!(
            "certificate expired at {}",
            format_utc(info.not_after)
        ));
    }
    if !info
        .extended_key_usages
        .iter()
        .any(|usage| usage == "emailprotection")
    {
        return Err(
            "certificate EKU does not include E-mail Protection (emailProtection)".to_string(),
        );
    }
    if !info.key_usages.iter().any(|usage| {
        matches!(
            usage.as_str(),
            "keyencipherment" | "keyagreement" | "dataencipherment"
        )
    }) {
        return Err(
            "certificate KeyUsage does not allow encryption (need Key Encipherment or Key Agreement)"
                .to_string(),
        );
    }
    let target = email.trim().to_ascii_lowercase();
    let matches = info
        .emails
        .iter()
        .any(|candidate| candidate.trim().eq_ignore_ascii_case(&target));
    if !matches {
        let listed = if info.emails.is_empty() {
            "(none)".to_string()
        } else {
            info.emails.join(", ")
        };
        return Err(format!(
            "certificate email addresses [{listed}] do not match {target}"
        ));
    }
    Ok(())
}

/// 从多张候选证书中选择一张有效证书。
///
/// 选择策略：过滤出通过 [`validate_certificate`] 的证书，取 `not_after` 最晚的一张；
/// 并列时取 `not_before` 较晚者，再按 `fingerprint_sha256` 字典序最小者稳定选择。
/// 没有有效证书时返回合并了所有拒绝原因的错误字符串。
pub fn select_valid_certificate(
    email: &str,
    candidates: Vec<CertCandidate>,
    now: DateTime<Utc>,
) -> std::result::Result<CertCandidate, String> {
    if candidates.is_empty() {
        return Err("no certificate provided".to_string());
    }
    let mut valid = Vec::new();
    let mut reasons = Vec::new();
    for candidate in candidates {
        match validate_certificate(&candidate.info, email, now) {
            Ok(()) => valid.push(candidate),
            Err(reason) => reasons.push(format!("{}: {reason}", candidate.info.fingerprint_sha256)),
        }
    }
    if valid.is_empty() {
        return Err(format!(
            "certificate validation failed: {}",
            reasons.join("; ")
        ));
    }
    valid.sort_by(|left, right| {
        right
            .info
            .not_after
            .cmp(&left.info.not_after)
            .then_with(|| right.info.not_before.cmp(&left.info.not_before))
            .then_with(|| {
                left.info
                    .fingerprint_sha256
                    .cmp(&right.info.fingerprint_sha256)
            })
    });
    Ok(valid.remove(0))
}

fn recipient_cert_from_candidate(
    email: &str,
    candidate: CertCandidate,
    source: &str,
) -> RecipientCert {
    RecipientCert {
        email: email.to_string(),
        cert_der: candidate.der,
        subject: candidate.info.subject,
        issuer: candidate.info.issuer,
        not_before: candidate.info.not_before,
        not_after: candidate.info.not_after,
        fingerprint_sha256: candidate.info.fingerprint_sha256,
        source: source.to_string(),
    }
}

fn cache_meta_from_info(info: &CertificateInfo) -> CertCacheMeta {
    CertCacheMeta {
        not_before: Some(format_utc(info.not_before)),
        not_after: Some(format_utc(info.not_after)),
        subject: Some(info.subject.clone()),
        issuer: Some(info.issuer.clone()),
    }
}

/// 查找收件人证书（缓存优先 / GAL 回退）。
///
/// 语义见模块文档；`missing` 中的原因是可读字符串。传输/DB/协议错误直接返回错误。
pub fn lookup_recipient_certs(
    transport: &dyn CommandTransport,
    store: &Store,
    runner: &dyn CommandRunner,
    emails: &[String],
    source_preference: CertSourcePreference,
    now: DateTime<Utc>,
) -> Result<CertLookupOutcome> {
    let requested = resolve::normalize_email_list(emails)?;
    let mut found_map: HashMap<String, RecipientCert> = HashMap::new();
    let mut missing_reasons: HashMap<String, String> = HashMap::new();
    let mut pending = Vec::new();

    for email in &requested {
        let mut cached_failure: Option<String> = None;
        if source_preference == CertSourcePreference::CacheFirst {
            let rows = store.cert_cache_for_email(email)?;
            let mut candidates = Vec::new();
            let mut parse_failures = Vec::new();
            for row in rows {
                match parse_certificate_der(&row.cert_der, runner) {
                    Ok(info) => candidates.push(CertCandidate {
                        der: row.cert_der,
                        info,
                        source: Some(row.source),
                    }),
                    Err(err) => parse_failures.push(err.to_string()),
                }
            }
            if !candidates.is_empty() {
                match select_valid_certificate(email, candidates, now) {
                    Ok(selected) => {
                        let source = selected
                            .source
                            .clone()
                            .unwrap_or_else(|| SOURCE_GAL.to_string());
                        found_map.insert(
                            email.clone(),
                            recipient_cert_from_candidate(email, selected, &source),
                        );
                        continue;
                    }
                    Err(reason) => {
                        let mut detail = reason;
                        if !parse_failures.is_empty() {
                            detail.push_str("; unparseable cached certificates: ");
                            detail.push_str(&parse_failures.join("; "));
                        }
                        cached_failure = Some(detail);
                    }
                }
            } else if !parse_failures.is_empty() {
                cached_failure = Some(format!("parse failed: {}", parse_failures.join("; ")));
            }
        }
        if let Some(reason) = cached_failure {
            missing_reasons.insert(
                email.clone(),
                format!("cached certificate unusable: {reason}"),
            );
        }
        pending.push(email.clone());
    }

    if !pending.is_empty() {
        let request = resolve::build_resolve_recipients_request(&pending, MAX_GAL_CERTIFICATES)?;
        let response_bytes =
            transport.post_without_response_snippet("ResolveRecipients", &request, true)?;
        let response: ResolveResponse =
            resolve::parse_resolve_recipients_response(&response_bytes)?;
        let fetched_at = format_utc(now);
        for email in &pending {
            let matching: Vec<&resolve::ResolveResponseEntry> = response
                .responses
                .iter()
                .filter(|entry| entry.to.trim().eq_ignore_ascii_case(email))
                .collect();
            let mut candidates = Vec::new();
            let mut parse_failures = Vec::new();
            let mut status_reasons = Vec::new();
            for entry in &matching {
                if let Some(status) = entry.status {
                    if status != 1 {
                        status_reasons.push(format!("ResolveRecipients Response Status={status}"));
                    }
                }
                for recipient in &entry.recipients {
                    if let Some(address) = &recipient.email_address {
                        if !address.trim().eq_ignore_ascii_case(email) {
                            continue;
                        }
                    }
                    let Some(certificates) = &recipient.certificates else {
                        continue;
                    };
                    if let Some(status) = certificates.status {
                        if status != 1 {
                            status_reasons.push(format!("Certificates Status={status}"));
                        }
                    }
                    for der in &certificates.certificates {
                        match parse_certificate_der(der, runner) {
                            Ok(info) => candidates.push(CertCandidate {
                                der: der.clone(),
                                info,
                                source: None,
                            }),
                            Err(err) => parse_failures.push(err.to_string()),
                        }
                    }
                }
            }

            let candidate_count = candidates.len();
            if candidate_count > 0 {
                match select_valid_certificate(email, candidates, now) {
                    Ok(selected) => {
                        let meta = cache_meta_from_info(&selected.info);
                        store.upsert_cert_cache(
                            email,
                            &selected.der,
                            &meta,
                            SOURCE_GAL,
                            &fetched_at,
                        )?;
                        found_map.insert(
                            email.clone(),
                            recipient_cert_from_candidate(email, selected, SOURCE_GAL),
                        );
                        continue;
                    }
                    Err(reason) => {
                        let mut parts = vec![reason];
                        if !parse_failures.is_empty() {
                            parts.push(format!(
                                "unparseable certificates: {}",
                                parse_failures.join("; ")
                            ));
                        }
                        if !status_reasons.is_empty() {
                            parts.push(status_reasons.join("; "));
                        }
                        let gal_reason = parts.join("; ");
                        merge_missing_reason(email, &mut missing_reasons, gal_reason);
                    }
                }
            } else {
                let gal_reason = if !parse_failures.is_empty() {
                    format!("certificate parse failed: {}", parse_failures.join("; "))
                } else if !status_reasons.is_empty() {
                    format!(
                        "no certificate returned by GAL ({})",
                        status_reasons.join("; ")
                    )
                } else if matching.is_empty() {
                    "no ResolveRecipients response (address not found in GAL)".to_string()
                } else {
                    "no certificate returned by GAL".to_string()
                };
                merge_missing_reason(email, &mut missing_reasons, gal_reason);
            }
        }
    }

    let mut found = Vec::new();
    let mut missing = Vec::new();
    for email in &requested {
        if let Some(cert) = found_map.remove(email) {
            found.push(cert);
        } else {
            let reason = missing_reasons
                .remove(email)
                .unwrap_or_else(|| "no certificate available".to_string());
            missing.push(MissingCert {
                email: email.clone(),
                reason,
            });
        }
    }
    Ok(CertLookupOutcome {
        requested,
        found,
        missing,
    })
}

/// 把 GAL 阶段的原因附加到已有缓存失败原因之后，返回 email key。
fn merge_missing_reason(
    email: &str,
    existing: &mut HashMap<String, String>,
    gal_reason: String,
) -> String {
    let combined = match existing.remove(email) {
        Some(cached) => format!("{cached}; GAL: {gal_reason}"),
        None => gal_reason,
    };
    existing.insert(email.to_string(), combined);
    email.to_string()
}

/// 自身证书兜底：若缺失地址 == 自身邮箱且配置了 `[smime] pfx_path`，提取 pfx 的 signer 证书。
///
/// - pfx 未配置 / 密码 env 未设置时保持 `missing` 不变并追加原因（不报错）；
/// - 提取/校验失败时保持 `missing` 并追加原因（不报错）；
/// - 成功时从 `missing` 移到 `found`，`source="pfx"`（不写 `cert_cache`），并按 `requested` 重排。
pub fn apply_own_pfx_fallback(
    outcome: &mut CertLookupOutcome,
    own_email: &str,
    smime_config: &SmimeConfig,
    pfx_pw_override: Option<&str>,
    runner: &dyn CommandRunner,
    now: DateTime<Utc>,
) -> Result<()> {
    let own = match resolve::normalize_email_address(own_email) {
        Ok(email) => email,
        Err(_) => return Ok(()),
    };
    let Some(index) = outcome.missing.iter().position(|item| item.email == own) else {
        return Ok(());
    };
    let (der, source, source_label): (Vec<u8>, String, &str) = match &smime_config.pfx_path {
        Some(pfx_path) => {
            let env_name = smime_config.effective_pfx_password_env().to_string();
            let password = match pfx_pw_override {
                Some(value) if !value.is_empty() => Some(value.to_string()),
                _ => match std::env::var(&env_name) {
                    Ok(value) if !value.is_empty() => Some(value),
                    _ => None,
                },
            };
            let Some(password) = password else {
                outcome.missing[index].reason.push_str(&format!(
                    "; pfx fallback unavailable: environment variable {env_name} is not set"
                ));
                return Ok(());
            };
            let der = match smime::extract_signer_cert_der_from_pfx(
                pfx_path, &env_name, &password, runner,
            ) {
                Ok(der) => der,
                Err(err) => {
                    outcome.missing[index]
                        .reason
                        .push_str(&format!("; pfx fallback failed: {err}"));
                    return Ok(());
                }
            };
            (der, SOURCE_PFX.to_string(), "pfx")
        }
        None => {
            #[cfg(windows)]
            {
                match crate::smime_windows::identity_cert_der_native(&own, smime_config) {
                    Ok(der) => (
                        der,
                        SOURCE_WINDOWS_STORE.to_string(),
                        "Windows certificate store",
                    ),
                    Err(err) => {
                        outcome.missing[index].reason.push_str(&format!(
                            "; Windows certificate store fallback failed: {err}"
                        ));
                        return Ok(());
                    }
                }
            }
            #[cfg(not(windows))]
            {
                return Ok(());
            }
        }
    };
    let info = match parse_certificate_der(&der, runner) {
        Ok(info) => info,
        Err(err) => {
            outcome.missing[index].reason.push_str(&format!(
                "; {source_label} signer certificate parse failed: {err}"
            ));
            return Ok(());
        }
    };
    match validate_certificate(&info, &own, now) {
        Ok(()) => {
            let cert = RecipientCert {
                email: own.clone(),
                cert_der: der,
                subject: info.subject,
                issuer: info.issuer,
                not_before: info.not_before,
                not_after: info.not_after,
                fingerprint_sha256: info.fingerprint_sha256,
                source,
            };
            outcome.missing.remove(index);
            outcome.found.push(cert);
            let position = |email: &str| {
                outcome
                    .requested
                    .iter()
                    .position(|requested| requested == email)
                    .unwrap_or(usize::MAX)
            };
            outcome.found.sort_by_key(|item| position(&item.email));
            outcome.missing.sort_by_key(|item| position(&item.email));
        }
        Err(reason) => {
            outcome.missing[index].reason.push_str(&format!(
                "; {source_label} signer certificate rejected: {reason}"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wbxml::tokens::PAGE_RESOLVE_RECIPIENTS;
    use crate::wbxml::{encode, WbxmlNode};
    use base64::Engine;
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command as ProcessCommand;
    use std::sync::atomic::{AtomicU64, Ordering};

    // ------------------------------------------------------------------
    // 纯逻辑测试
    // ------------------------------------------------------------------

    fn sample_info(
        email: &str,
        not_before: &str,
        not_after: &str,
        eku: &[&str],
        ku: &[&str],
        fingerprint: &str,
    ) -> CertificateInfo {
        CertificateInfo {
            subject: format!("CN={email}"),
            issuer: "CN=Test CA".to_string(),
            not_before: DateTime::parse_from_rfc3339(not_before)
                .unwrap()
                .with_timezone(&Utc),
            not_after: DateTime::parse_from_rfc3339(not_after)
                .unwrap()
                .with_timezone(&Utc),
            emails: vec![email.to_string()],
            extended_key_usages: eku.iter().map(|value| value.to_string()).collect(),
            key_usages: ku.iter().map(|value| value.to_string()).collect(),
            fingerprint_sha256: fingerprint.to_string(),
        }
    }

    fn fixed_now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-22T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn parse_metadata_extracts_fields_and_normalizes_extensions() {
        let metadata = concat!(
            "subject=emailAddress=Alice@Example.com,CN=Alice\n",
            "issuer=CN=Test CA\n",
            "notBefore=Apr 30 00:00:00 2025 GMT\n",
            "notAfter=Apr 29 23:59:59 2030 GMT\n",
            "sha256 Fingerprint=AA:BB:CC\n",
            "X509v3 Extended Key Usage: \n",
            "    E-mail Protection, TLS Web Client Authentication\n",
            "X509v3 Key Usage: \n",
            "    Digital Signature, Key Encipherment\n",
        );
        let info = parse_x509_metadata(
            metadata,
            "Alice@Example.com\nalt@example.com\nalt@example.com\n",
        )
        .expect("parse metadata");
        assert_eq!(info.subject, "emailAddress=Alice@Example.com,CN=Alice");
        assert_eq!(info.issuer, "CN=Test CA");
        assert_eq!(format_utc(info.not_before), "2025-04-30T00:00:00Z");
        assert_eq!(format_utc(info.not_after), "2030-04-29T23:59:59Z");
        assert_eq!(info.fingerprint_sha256, "AA:BB:CC");
        assert_eq!(
            info.emails,
            vec![
                "Alice@Example.com".to_string(),
                "alt@example.com".to_string()
            ]
        );
        assert_eq!(
            info.extended_key_usages,
            vec![
                "emailprotection".to_string(),
                "tlswebclientauthentication".to_string()
            ]
        );
        assert_eq!(
            info.key_usages,
            vec![
                "digitalsignature".to_string(),
                "keyencipherment".to_string()
            ]
        );
    }

    #[test]
    fn parse_openssl_dates_handles_single_digit_day_and_bad_input() {
        let dt = parse_openssl_gmt_time("Dec 1 01:02:03 2026 GMT").expect("date");
        assert_eq!(format_utc(dt), "2026-12-01T01:02:03Z");
        let dt = parse_openssl_gmt_time("Jan 05 23:59:59 2030 UTC").expect("date");
        assert_eq!(format_utc(dt), "2030-01-05T23:59:59Z");
        assert!(parse_openssl_gmt_time("not a date").is_err());
        assert!(parse_openssl_gmt_time("").is_err());
    }

    #[test]
    fn parse_metadata_requires_core_fields() {
        assert!(parse_x509_metadata("subject=CN=A\n", "").is_err());
        assert!(parse_x509_metadata(
            "subject=CN=A\nissuer=CN=B\nnotBefore=Jan 01 00:00:00 2025 GMT\nnotAfter=Jan 01 00:00:00 2030 GMT\n",
            ""
        )
        .is_err());
    }

    #[test]
    fn validate_accepts_valid_certificate_and_rejects_each_rule() {
        let now = fixed_now();
        let valid = sample_info(
            "alice@example.com",
            "2025-01-01T00:00:00Z",
            "2030-01-01T00:00:00Z",
            &["emailprotection"],
            &["digitalsignature", "keyencipherment"],
            "AA",
        );
        assert!(validate_certificate(&valid, "ALICE@example.com", now).is_ok());

        let not_yet = sample_info(
            "alice@example.com",
            "2027-01-01T00:00:00Z",
            "2030-01-01T00:00:00Z",
            &["emailprotection"],
            &["keyencipherment"],
            "AA",
        );
        let err = validate_certificate(&not_yet, "alice@example.com", now).unwrap_err();
        assert!(err.contains("not yet valid"), "err={err}");

        let expired = sample_info(
            "alice@example.com",
            "2020-01-01T00:00:00Z",
            "2026-12-22T00:00:00Z",
            &["emailprotection"],
            &["keyencipherment"],
            "AA",
        );
        let err = validate_certificate(&expired, "alice@example.com", now).unwrap_err();
        assert!(err.contains("expired"), "err={err}");

        let no_eku = sample_info(
            "alice@example.com",
            "2025-01-01T00:00:00Z",
            "2030-01-01T00:00:00Z",
            &["serverauth"],
            &["keyencipherment"],
            "AA",
        );
        let err = validate_certificate(&no_eku, "alice@example.com", now).unwrap_err();
        assert!(err.contains("EKU"), "err={err}");

        let no_ku = sample_info(
            "alice@example.com",
            "2025-01-01T00:00:00Z",
            "2030-01-01T00:00:00Z",
            &["emailprotection"],
            &["digitalsignature"],
            "AA",
        );
        let err = validate_certificate(&no_ku, "alice@example.com", now).unwrap_err();
        assert!(err.contains("KeyUsage"), "err={err}");

        let wrong_email = sample_info(
            "bob@example.com",
            "2025-01-01T00:00:00Z",
            "2030-01-01T00:00:00Z",
            &["emailprotection"],
            &["keyencipherment"],
            "AA",
        );
        let err = validate_certificate(&wrong_email, "alice@example.com", now).unwrap_err();
        assert!(err.contains("do not match"), "err={err}");
        assert!(
            err.contains(
                "certificate email addresses [bob@example.com] do not match alice@example.com"
            ),
            "err={err}"
        );
        assert!(err.contains("bob@example.com"), "err={err}");
        assert!(err.contains("alice@example.com"), "err={err}");

        let ecdh = sample_info(
            "alice@example.com",
            "2025-01-01T00:00:00Z",
            "2030-01-01T00:00:00Z",
            &["emailprotection"],
            &["keyagreement"],
            "AA",
        );
        assert!(validate_certificate(&ecdh, "alice@example.com", now).is_ok());

        // 边界：notBefore == now 有效；now == notAfter 无效。
        let boundary_start = sample_info(
            "alice@example.com",
            "2026-12-22T00:00:00Z",
            "2030-01-01T00:00:00Z",
            &["emailprotection"],
            &["keyencipherment"],
            "AA",
        );
        assert!(validate_certificate(&boundary_start, "alice@example.com", now).is_ok());
        let boundary_end = sample_info(
            "alice@example.com",
            "2025-01-01T00:00:00Z",
            "2026-12-22T00:00:00Z",
            &["emailprotection"],
            &["keyencipherment"],
            "AA",
        );
        assert!(validate_certificate(&boundary_end, "alice@example.com", now).is_err());
    }

    #[test]
    fn select_valid_certificate_chooses_latest_not_after_and_reports_reasons() {
        let now = fixed_now();
        let make = |fp: &str, not_after: &str| CertCandidate {
            der: fp.as_bytes().to_vec(),
            info: sample_info(
                "alice@example.com",
                "2025-01-01T00:00:00Z",
                not_after,
                &["emailprotection"],
                &["keyencipherment"],
                fp,
            ),
            source: Some("gal".to_string()),
        };
        let selected = select_valid_certificate(
            "alice@example.com",
            vec![
                make("BB", "2029-01-01T00:00:00Z"),
                make("AA", "2031-01-01T00:00:00Z"),
                make("CC", "2030-01-01T00:00:00Z"),
            ],
            now,
        )
        .expect("select");
        assert_eq!(selected.info.fingerprint_sha256, "AA");
        assert_eq!(selected.der, b"AA".to_vec());

        let err = select_valid_certificate(
            "alice@example.com",
            vec![
                {
                    let mut candidate = make("DD", "2020-01-01T00:00:00Z");
                    candidate.info.not_before =
                        DateTime::parse_from_rfc3339("2019-01-01T00:00:00Z")
                            .unwrap()
                            .with_timezone(&Utc);
                    candidate
                },
                {
                    let mut candidate = make("EE", "2030-01-01T00:00:00Z");
                    candidate.info.extended_key_usages = vec!["serverauth".to_string()];
                    candidate
                },
            ],
            now,
        )
        .expect_err("no valid");
        assert!(err.contains("DD"), "err={err}");
        assert!(err.contains("EE"), "err={err}");
        assert!(err.contains("expired"), "err={err}");
        assert!(err.contains("EKU"), "err={err}");
    }

    // ------------------------------------------------------------------
    // 合成证书 / mock 集成测试
    // ------------------------------------------------------------------

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "eas-cli-certs-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self, name: impl AsRef<std::path::Path>) -> PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 探测 OpenSSL 版本与 `req -not_before/-not_after` 能力（需要 OpenSSL 3.5+/4.x）。
    /// 不满足时相关测试跳过并打印，而不是失败。
    fn openssl_available() -> bool {
        let Ok(version) = ProcessCommand::new("openssl").arg("version").output() else {
            return false;
        };
        if !version.status.success() {
            return false;
        }
        let version_text = String::from_utf8_lossy(&version.stdout);
        if version_text.contains("LibreSSL") || !version_text.contains("OpenSSL") {
            return false;
        }
        let Some(version_token) = version_text.split_whitespace().nth(1) else {
            return false;
        };
        let mut parts = version_token.split('.');
        let major: u32 = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        let minor: u32 = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
        if major < 3 || (major == 3 && minor < 5) {
            return false;
        }
        let Ok(help) = ProcessCommand::new("openssl")
            .args(["req", "-help"])
            .output()
        else {
            return false;
        };
        let mut help_text = String::from_utf8_lossy(&help.stdout).into_owned();
        help_text.push_str(&String::from_utf8_lossy(&help.stderr));
        help_text.contains("-not_before") && help_text.contains("-not_after")
    }

    fn run_openssl(args: &[&str]) {
        let output = ProcessCommand::new("openssl")
            .args(args)
            .output()
            .expect("run openssl");
        assert!(
            output.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn run_openssl_with_env(args: &[&str], env: &[(&str, &str)]) {
        let mut command = ProcessCommand::new("openssl");
        command.args(args);
        for (key, value) in env {
            command.env(key, value);
        }
        let output = command.output().expect("run openssl");
        assert!(
            output.status.success(),
            "openssl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// 生成自签合成证书（DER），可控制日期、EKU、KeyUsage、email。
    fn make_cert(
        dir: &TempDir,
        name: &str,
        email: &str,
        not_before: &str,
        not_after: &str,
        eku: Option<&str>,
        key_usage: Option<&str>,
    ) -> Vec<u8> {
        let key = dir.path(format!("{name}.key"));
        let pem = dir.path(format!("{name}.pem"));
        let der = dir.path(format!("{name}.der"));
        let subject = format!("/CN={name}/emailAddress={email}");
        let mut args: Vec<String> = vec![
            "req".into(),
            "-x509".into(),
            "-newkey".into(),
            "rsa:2048".into(),
            "-nodes".into(),
            "-keyout".into(),
            key.to_string_lossy().into_owned(),
            "-out".into(),
            pem.to_string_lossy().into_owned(),
            "-subj".into(),
            subject,
            "-not_before".into(),
            not_before.to_string(),
            "-not_after".into(),
            not_after.to_string(),
            "-addext".into(),
            format!("subjectAltName=email:{email}"),
        ];
        if let Some(eku) = eku {
            args.push("-addext".into());
            args.push(format!("extendedKeyUsage={eku}"));
        }
        if let Some(key_usage) = key_usage {
            args.push("-addext".into());
            args.push(format!("keyUsage={key_usage}"));
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_openssl(&arg_refs);
        run_openssl(&[
            "x509",
            "-in",
            &pem.to_string_lossy(),
            "-outform",
            "DER",
            "-out",
            &der.to_string_lossy(),
        ]);
        fs::read(&der).expect("read synthetic DER")
    }

    /// 生成带私钥的自签合成证书并导出 PKCS#12（密码只经子进程 env 传递）。
    fn make_pfx(
        dir: &TempDir,
        name: &str,
        email: &str,
        not_before: &str,
        not_after: &str,
        pfx_password: &str,
    ) -> PathBuf {
        let _ = make_cert(
            dir,
            name,
            email,
            not_before,
            not_after,
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let key = dir.path(format!("{name}.key"));
        let pem = dir.path(format!("{name}.pem"));
        let pfx = dir.path(format!("{name}.p12"));
        let key_str = key.to_string_lossy().into_owned();
        let pem_str = pem.to_string_lossy().into_owned();
        let pfx_str = pfx.to_string_lossy().into_owned();
        run_openssl_with_env(
            &[
                "pkcs12",
                "-export",
                "-out",
                &pfx_str,
                "-inkey",
                &key_str,
                "-in",
                &pem_str,
                "-passout",
                "env:TEST_CERTS_PFX_PW",
            ],
            &[("TEST_CERTS_PFX_PW", pfx_password)],
        );
        pfx
    }

    struct MockTransport {
        responses: RefCell<Vec<Result<Vec<u8>>>>,
        requests: RefCell<Vec<(String, Vec<u8>, bool)>>,
    }

    impl MockTransport {
        fn new(responses: Vec<Result<Vec<u8>>>) -> Self {
            Self {
                responses: RefCell::new(responses),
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
            let mut responses = self.responses.borrow_mut();
            if responses.is_empty() {
                Ok(Vec::new())
            } else {
                responses.remove(0)
            }
        }
    }

    fn resolve_response_fixture(entries: &[(&str, Vec<Vec<u8>>)]) -> Vec<u8> {
        let mut children = vec![WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1")];
        for (email, certs) in entries {
            let mut cert_children = vec![
                WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                WbxmlNode::text(
                    PAGE_RESOLVE_RECIPIENTS,
                    "CertificateCount",
                    certs.len().to_string(),
                ),
            ];
            for der in certs {
                let b64 = base64::engine::general_purpose::STANDARD.encode(der);
                cert_children.push(WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Certificate", b64));
            }
            let recipient = WbxmlNode::with_children(
                PAGE_RESOLVE_RECIPIENTS,
                "Recipient",
                vec![
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Type", "1"),
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "DisplayName", "Test"),
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "EmailAddress", *email),
                    WbxmlNode::with_children(
                        PAGE_RESOLVE_RECIPIENTS,
                        "Certificates",
                        cert_children,
                    ),
                ],
            );
            children.push(WbxmlNode::with_children(
                PAGE_RESOLVE_RECIPIENTS,
                "Response",
                vec![
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "To", *email),
                    WbxmlNode::text(PAGE_RESOLVE_RECIPIENTS, "Status", "1"),
                    recipient,
                ],
            ));
        }
        encode(&WbxmlNode::with_children(
            PAGE_RESOLVE_RECIPIENTS,
            "ResolveRecipients",
            children,
        ))
        .expect("encode resolve response")
    }

    fn open_store(dir: &TempDir) -> Store {
        Store::open(&dir.path("eas.db")).expect("open store")
    }

    #[test]
    fn parse_certificate_der_reads_synthetic_certificate_with_openssl() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("parse_real");
        let der = make_cert(
            &dir,
            "Alice",
            "alice@example.com",
            "20250101000000Z",
            "20300101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let runner = smime::SystemRunner;
        let info = parse_certificate_der(&der, &runner).expect("parse real cert");
        assert!(
            info.subject.contains("alice@example.com"),
            "{}",
            info.subject
        );
        assert!(info
            .emails
            .iter()
            .any(|e| e.eq_ignore_ascii_case("alice@example.com")));
        assert!(info
            .extended_key_usages
            .iter()
            .any(|u| u == "emailprotection"));
        assert!(info.key_usages.iter().any(|u| u == "keyencipherment"));
        assert_eq!(format_utc(info.not_before), "2025-01-01T00:00:00Z");
        assert_eq!(format_utc(info.not_after), "2030-01-01T00:00:00Z");
        assert!(!info.fingerprint_sha256.is_empty());
        assert!(validate_certificate(&info, "alice@example.com", fixed_now()).is_ok());
    }

    #[test]
    fn parse_certificate_der_rejects_garbage() {
        let runner = smime::SystemRunner;
        let err = parse_certificate_der(b"not a certificate", &runner).expect_err("garbage");
        assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
        let err = parse_certificate_der(&[], &runner).expect_err("empty");
        assert!(matches!(err, Error::Protocol(_)));
    }

    #[test]
    fn lookup_uses_gal_once_with_one_to_per_address_and_caches_result() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("gal_cache");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let alice_der = make_cert(
            &dir,
            "Alice",
            "alice@example.com",
            "20250101000000Z",
            "20300101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let bob_der = make_cert(
            &dir,
            "Bob",
            "bob@example.com",
            "20250101000000Z",
            "20310101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let response = resolve_response_fixture(&[
            ("alice@example.com", vec![alice_der.clone()]),
            ("bob@example.com", vec![bob_der.clone()]),
        ]);
        let transport = MockTransport::new(vec![Ok(response)]);
        let outcome = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &[
                "Alice@Example.com".to_string(),
                "bob@example.com".to_string(),
                "alice@example.com".to_string(),
            ],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect("lookup");

        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].0, "ResolveRecipients");
        assert!(requests[0].2, "ResolveRecipients must be idempotent");
        let nodes = crate::wbxml::decode(&requests[0].1).expect("decode request");
        let root = &nodes[0];
        let tos: Vec<_> = root
            .children
            .iter()
            .filter(|node| node.name == Some("To"))
            .map(|node| node.text_value().unwrap().to_string())
            .collect();
        assert_eq!(tos, vec!["alice@example.com", "bob@example.com"]);
        let options = root
            .child_named(PAGE_RESOLVE_RECIPIENTS, "Options")
            .unwrap();
        assert_eq!(
            options
                .child_named(PAGE_RESOLVE_RECIPIENTS, "CertificateRetrieval")
                .and_then(WbxmlNode::text_value),
            Some("1")
        );
        assert_eq!(
            options
                .child_named(PAGE_RESOLVE_RECIPIENTS, "MaxCertificates")
                .and_then(WbxmlNode::text_value),
            Some("5")
        );

        assert_eq!(
            outcome.requested,
            vec!["alice@example.com", "bob@example.com"]
        );
        assert!(outcome.missing.is_empty());
        assert_eq!(outcome.found.len(), 2);
        assert_eq!(outcome.found[0].email, "alice@example.com");
        assert_eq!(outcome.found[0].cert_der, alice_der);
        assert_eq!(outcome.found[0].source, SOURCE_GAL);
        assert_eq!(outcome.found[1].cert_der, bob_der);

        // 写入缓存，source='gal'
        let cached = store.cert_cache_for_email("alice@example.com").unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].cert_der, alice_der);
        assert_eq!(cached[0].source, "gal");
        assert_eq!(cached[0].not_after.as_deref(), Some("2030-01-01T00:00:00Z"));
        assert_eq!(cached[0].fetched_at, "2026-12-22T00:00:00Z");

        // 第二次查询走缓存，不再发请求。
        let transport = MockTransport::new(vec![]);
        let second = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &[
                "alice@example.com".to_string(),
                "bob@example.com".to_string(),
            ],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect("second lookup");
        assert!(transport.requests().is_empty());
        assert_eq!(second.found.len(), 2);
        assert_eq!(second.found[1].cert_der, bob_der);
        assert_eq!(second.found[1].source, "gal");
    }

    #[test]
    fn lookup_selects_newest_valid_gal_certificate_and_rejects_invalid_ones() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("select_gal");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let old_der = make_cert(
            &dir,
            "AliceOld",
            "alice@example.com",
            "20200101000000Z",
            "20290101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let new_der = make_cert(
            &dir,
            "AliceNew",
            "alice@example.com",
            "20250101000000Z",
            "20310101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let expired_der = make_cert(
            &dir,
            "AliceExpired",
            "alice@example.com",
            "20200101000000Z",
            "20210101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let no_eku_der = make_cert(
            &dir,
            "BobNoEku",
            "bob@example.com",
            "20250101000000Z",
            "20300101000000Z",
            None,
            Some("digitalSignature,keyEncipherment"),
        );
        let no_ku_der = make_cert(
            &dir,
            "CarolNoKu",
            "carol@example.com",
            "20250101000000Z",
            "20300101000000Z",
            Some("emailProtection"),
            Some("digitalSignature"),
        );
        let wrong_email_der = make_cert(
            &dir,
            "DaveWrong",
            "someone-else@example.com",
            "20250101000000Z",
            "20300101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let response = resolve_response_fixture(&[
            (
                "alice@example.com",
                vec![expired_der, old_der.clone(), new_der.clone()],
            ),
            ("bob@example.com", vec![no_eku_der]),
            ("carol@example.com", vec![no_ku_der]),
            ("dave@example.com", vec![wrong_email_der]),
        ]);
        let transport = MockTransport::new(vec![Ok(response)]);
        let outcome = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &[
                "alice@example.com".to_string(),
                "bob@example.com".to_string(),
                "carol@example.com".to_string(),
                "dave@example.com".to_string(),
                "external@example.org".to_string(),
            ],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect("lookup");
        assert_eq!(outcome.found.len(), 1);
        assert_eq!(outcome.found[0].email, "alice@example.com");
        assert_eq!(outcome.found[0].cert_der, new_der);
        assert_eq!(outcome.missing.len(), 4);
        let bob = &outcome.missing[0];
        assert_eq!(bob.email, "bob@example.com");
        assert!(bob.reason.contains("EKU"), "reason={}", bob.reason);
        let carol = &outcome.missing[1];
        assert!(carol.reason.contains("KeyUsage"), "reason={}", carol.reason);
        let dave = &outcome.missing[2];
        assert!(
            dave.reason.contains("do not match"),
            "reason={}",
            dave.reason
        );
        let external = &outcome.missing[3];
        assert_eq!(external.email, "external@example.org");
        assert!(
            external.reason.contains("no ResolveRecipients response"),
            "reason={}",
            external.reason
        );
    }

    #[test]
    fn lookup_reports_resolve_transport_and_protocol_errors() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("gal_error");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let transport = MockTransport::new(vec![Err(Error::Network("boom".to_string()))]);
        let err = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &["alice@example.com".to_string()],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect_err("network error");
        assert!(matches!(err, Error::Network(_)), "err={err:?}");

        let transport = MockTransport::new(vec![Ok(vec![])]);
        let err = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &["alice@example.com".to_string()],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect_err("empty response");
        assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
    }

    #[test]
    fn lookup_resolve_recipients_500_does_not_echo_hidden_bcc() {
        use crate::eas::transport::{
            test_support::{MockResponse, MockServer},
            Scheme, Transport, TransportConfig,
        };
        use std::time::Duration;

        let hidden_bcc = "hidden-bcc@example.com";
        let server = MockServer::start(vec![MockResponse::status(
            500,
            format!("HTTP 500 echoed {hidden_bcc}"),
        )]);
        let transport = Transport::new(
            TransportConfig::new(
                server.host(),
                "alice@example.com",
                "fake-pass-123",
                "eascli-cert-test",
                "eascli",
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_secs(2))
            .with_retry(0, Duration::ZERO),
        );
        let dir = TempDir::new("resolve_no_snippet");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let err = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &[hidden_bcc.to_string()],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect_err("HTTP 500");
        assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
        let text = err.to_string();
        assert!(text.contains("500"), "{text}");
        assert!(!text.contains(hidden_bcc), "{text}");
        assert!(!text.contains("echoed"), "{text}");
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn lookup_resolve_recipients_302_does_not_echo_location() {
        use crate::eas::transport::{
            test_support::{MockResponse, MockServer},
            Scheme, Transport, TransportConfig,
        };
        use std::time::Duration;

        let hidden_bcc = "hidden-bcc@example.com";
        let encoded_bcc = "hidden-bcc%40example.com";
        let other_encoded_bcc = "hidden%40example.com";
        let location = format!(
            "http://evil.example/next?to={encoded_bcc}&bcc={other_encoded_bcc}&raw={hidden_bcc}"
        );
        let server = MockServer::start(vec![
            MockResponse::status(302, "echoed hidden").header("Location", &location),
            MockResponse::ok(Vec::new()),
        ]);
        let transport = Transport::new(
            TransportConfig::new(
                server.host(),
                "alice@example.com",
                "fake-pass-123",
                "eascli-cert-test",
                "eascli",
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_secs(2))
            .with_retry(3, Duration::ZERO),
        );
        let dir = TempDir::new("resolve_302_no_location");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let err = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &[hidden_bcc.to_string()],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect_err("302 redirect");
        assert!(matches!(err, Error::Protocol(_)), "err={err:?}");
        let text = err.to_string();
        assert!(text.contains("302"), "{text}");
        assert!(text.contains("redirect not followed"), "{text}");
        for forbidden in [
            "Location",
            "evil.example",
            "/next",
            hidden_bcc,
            encoded_bcc,
            other_encoded_bcc,
            "echoed",
        ] {
            assert!(!text.contains(forbidden), "{forbidden}: {text}");
        }
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn lookup_cache_corrupt_and_expired_certs_fall_back_to_gal_and_refresh_bypasses_cache() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("cache_invalid");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        // 真实已过期证书（固定 now=2026-12-22），以及一张损坏 DER。
        let expired_der = make_cert(
            &dir,
            "AliceExpired",
            "alice@example.com",
            "20200101000000Z",
            "20210101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let new_der = make_cert(
            &dir,
            "AliceNew",
            "alice@example.com",
            "20250101000000Z",
            "20320101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        // 缓存里放损坏 DER 和一张过期旧证书：CacheFirst 校验都不可用，回退 GAL 取 new_der。
        let meta = CertCacheMeta::default();
        store
            .upsert_cert_cache(
                "alice@example.com",
                b"corrupt-der",
                &meta,
                "gal",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        store
            .upsert_cert_cache(
                "alice@example.com",
                &expired_der,
                &meta,
                "gal",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        let response = resolve_response_fixture(&[("alice@example.com", vec![new_der.clone()])]);
        let transport = MockTransport::new(vec![Ok(response)]);
        let outcome = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &["alice@example.com".to_string()],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect("lookup");
        assert_eq!(outcome.found.len(), 1);
        assert_eq!(outcome.found[0].cert_der, new_der);
        assert_eq!(transport.requests().len(), 1);

        // RefreshGal 忽略缓存（即使缓存里有有效 new_der），重新请求 GAL。
        let refresh_der = make_cert(
            &dir,
            "AliceRefresh",
            "alice@example.com",
            "20250101000000Z",
            "20330101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let transport = MockTransport::new(vec![Ok(resolve_response_fixture(&[(
            "alice@example.com",
            vec![refresh_der.clone()],
        )]))]);
        let outcome = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &["alice@example.com".to_string()],
            CertSourcePreference::RefreshGal,
            fixed_now(),
        )
        .expect("refresh");
        assert_eq!(outcome.found.len(), 1);
        assert_eq!(outcome.found[0].cert_der, refresh_der);
        assert_eq!(transport.requests().len(), 1);
    }

    #[test]
    fn lookup_expired_cached_cert_alone_reports_expired_reason_after_gal_fallback() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("cache_expired_reason");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let expired_der = make_cert(
            &dir,
            "AliceExpiredOnly",
            "alice@example.com",
            "20200101000000Z",
            "20210101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        store
            .upsert_cert_cache(
                "alice@example.com",
                &expired_der,
                &CertCacheMeta::default(),
                "gal",
                "2026-01-01T00:00:00Z",
            )
            .unwrap();
        // GAL 也没有返回证书：missing reason 应保留缓存证书过期原因并合并 GAL 原因。
        let transport = MockTransport::new(vec![Ok(resolve_response_fixture(&[(
            "alice@example.com",
            vec![],
        )]))]);
        let outcome = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &["alice@example.com".to_string()],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect("lookup");
        assert!(outcome.found.is_empty());
        assert_eq!(outcome.missing.len(), 1);
        let reason = &outcome.missing[0].reason;
        assert!(
            reason.contains("cached certificate unusable"),
            "reason={reason}"
        );
        assert!(reason.contains("expired"), "reason={reason}");
        assert!(reason.contains("GAL"), "reason={reason}");
    }

    #[test]
    fn lookup_prefers_manual_and_signed_mail_cache_sources() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("cache_sources");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let manual_der = make_cert(
            &dir,
            "AliceManual",
            "alice@example.com",
            "20250101000000Z",
            "20300101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        let signed_der = make_cert(
            &dir,
            "BobSigned",
            "bob@example.com",
            "20250101000000Z",
            "20300101000000Z",
            Some("emailProtection"),
            Some("digitalSignature,keyEncipherment"),
        );
        for (email, der, source) in [
            ("alice@example.com", manual_der.clone(), "manual"),
            ("bob@example.com", signed_der.clone(), "signed_mail"),
        ] {
            let info = parse_certificate_der(&der, &runner).unwrap();
            store
                .upsert_cert_cache(
                    email,
                    &der,
                    &cache_meta_from_info(&info),
                    source,
                    "2026-12-01T00:00:00Z",
                )
                .unwrap();
        }
        let transport = MockTransport::new(vec![]);
        let outcome = lookup_recipient_certs(
            &transport,
            &store,
            &runner,
            &[
                "alice@example.com".to_string(),
                "bob@example.com".to_string(),
            ],
            CertSourcePreference::CacheFirst,
            fixed_now(),
        )
        .expect("lookup");
        assert!(transport.requests().is_empty());
        assert_eq!(outcome.found[0].source, "manual");
        assert_eq!(outcome.found[1].source, "signed_mail");
        assert_eq!(outcome.found[0].cert_der, manual_der);
        assert_eq!(outcome.found[1].cert_der, signed_der);
    }

    // ------------------------------------------------------------------
    // 自身 pfx 证书兜底测试
    // ------------------------------------------------------------------

    fn outcome_with_requested(
        requested: &[&str],
        found: Vec<RecipientCert>,
        missing: &[(&str, &str)],
    ) -> CertLookupOutcome {
        CertLookupOutcome {
            requested: requested.iter().map(|email| email.to_string()).collect(),
            found,
            missing: missing
                .iter()
                .map(|(email, reason)| MissingCert {
                    email: email.to_string(),
                    reason: reason.to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn apply_own_pfx_fallback_success_adds_pfx_source_reorders_and_skips_cache() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("pfx_fallback_ok");
        let store = open_store(&dir);
        let runner = smime::SystemRunner;
        let secret = "{{SECRET_m2v6v4mc}}";
        let pfx = make_pfx(
            &dir,
            "AliceOwn",
            "alice@example.com",
            "20250101000000Z",
            "20300101000000Z",
            secret,
        );
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_CERTS_PFX_OK".to_string()),
            ..SmimeConfig::default()
        };
        let bob = RecipientCert {
            email: "bob@example.com".to_string(),
            cert_der: vec![0x30, 0x01],
            subject: "CN=Bob".to_string(),
            issuer: "CN=Test CA".to_string(),
            not_before: fixed_now(),
            not_after: fixed_now(),
            fingerprint_sha256: "bob-fp".to_string(),
            source: "gal".to_string(),
        };
        // 故意让初始 found/missing 顺序与 requested 不同，验证兜底后按 requested 重排。
        let mut outcome = outcome_with_requested(
            &[
                "alice@example.com",
                "bob@example.com",
                "carol@example.com",
                "dave@example.com",
            ],
            vec![bob],
            &[
                ("alice@example.com", "no ResolveRecipients response"),
                ("dave@example.com", "no certificate"),
                ("carol@example.com", "no certificate"),
            ],
        );
        apply_own_pfx_fallback(
            &mut outcome,
            "Alice@Example.com",
            &config,
            Some(secret),
            &runner,
            fixed_now(),
        )
        .expect("fallback");
        let found_emails: Vec<_> = outcome
            .found
            .iter()
            .map(|cert| cert.email.as_str())
            .collect();
        assert_eq!(found_emails, vec!["alice@example.com", "bob@example.com"]);
        let missing_emails: Vec<_> = outcome
            .missing
            .iter()
            .map(|item| item.email.as_str())
            .collect();
        assert_eq!(
            missing_emails,
            vec!["carol@example.com", "dave@example.com"]
        );
        let alice = &outcome.found[0];
        assert_eq!(alice.source, SOURCE_PFX);
        assert!(!alice.cert_der.is_empty());
        assert!(
            alice.subject.contains("alice@example.com"),
            "{}",
            alice.subject
        );
        let info = parse_certificate_der(&alice.cert_der, &runner).expect("parse pfx cert");
        assert!(validate_certificate(&info, "alice@example.com", fixed_now()).is_ok());
        // pfx 兜底不写 cert_cache。
        assert!(store.list_cert_cache().expect("list cache").is_empty());
        assert!(store
            .cert_cache_for_email("alice@example.com")
            .expect("cache lookup")
            .is_empty());
    }

    #[test]
    fn apply_own_pfx_fallback_rejects_expired_or_wrong_email_signer_with_reason_and_no_password_leak(
    ) {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("pfx_fallback_expired");
        let runner = smime::SystemRunner;
        let secret = "{{SECRET_nygnq4gd}}";
        let pfx = make_pfx(
            &dir,
            "AliceExpiredPfx",
            "alice@example.com",
            "20200101000000Z",
            "20210101000000Z",
            secret,
        );
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_CERTS_PFX_EXPIRED".to_string()),
            ..SmimeConfig::default()
        };
        let mut outcome = outcome_with_requested(
            &["alice@example.com"],
            vec![],
            &[("alice@example.com", "no ResolveRecipients response")],
        );
        apply_own_pfx_fallback(
            &mut outcome,
            "alice@example.com",
            &config,
            Some(secret),
            &runner,
            fixed_now(),
        )
        .expect("fallback should not error");
        assert!(outcome.found.is_empty());
        assert_eq!(outcome.missing.len(), 1);
        let reason = &outcome.missing[0].reason;
        assert!(
            reason.contains("pfx signer certificate rejected"),
            "reason={reason}"
        );
        assert!(reason.contains("expired"), "reason={reason}");
        assert!(
            !reason.contains(secret),
            "reason leaked pfx password: {reason}"
        );
        // CLI 错误文案（certs_missing_error）同样不得包含 pfx 密码。
        let cli_error = crate::certs_missing_error(&outcome).expect("missing CLI error");
        let cli_text = cli_error.to_string();
        assert!(cli_text.contains("alice@example.com"), "{cli_text}");
        assert!(cli_text.contains("expired"), "{cli_text}");
        assert!(
            !cli_text.contains(secret),
            "CLI error leaked pfx password: {cli_text}"
        );

        // pfx signer 证书 email 不匹配自身地址同样被拒绝并附原因。
        let wrong_email_pfx = make_pfx(
            &dir,
            "AliceWrongEmailPfx",
            "someone-else@example.com",
            "20250101000000Z",
            "20300101000000Z",
            secret,
        );
        let wrong_email_config = SmimeConfig {
            pfx_path: Some(wrong_email_pfx),
            pfx_password_env: Some("EAS_TEST_CERTS_PFX_WRONG_EMAIL".to_string()),
            ..SmimeConfig::default()
        };
        let mut wrong_email_outcome = outcome_with_requested(
            &["alice@example.com"],
            vec![],
            &[("alice@example.com", "no ResolveRecipients response")],
        );
        apply_own_pfx_fallback(
            &mut wrong_email_outcome,
            "alice@example.com",
            &wrong_email_config,
            Some(secret),
            &runner,
            fixed_now(),
        )
        .expect("fallback should not error");
        assert!(wrong_email_outcome.found.is_empty());
        let wrong_email_reason = &wrong_email_outcome.missing[0].reason;
        assert!(
            wrong_email_reason.contains("pfx signer certificate rejected"),
            "reason={wrong_email_reason}"
        );
        assert!(
            wrong_email_reason.contains("do not match"),
            "reason={wrong_email_reason}"
        );
        assert!(
            !wrong_email_reason.contains(secret),
            "reason leaked pfx password: {wrong_email_reason}"
        );
    }

    #[test]
    fn apply_own_pfx_fallback_wrong_password_redacts_secret_and_unset_env_reports_reason() {
        if !openssl_available() {
            eprintln!("skipping: OpenSSL 3.5+ with -not_before/-not_after is unavailable");
            return;
        }
        let dir = TempDir::new("pfx_fallback_pw");
        let runner = smime::SystemRunner;
        let real_password = "{{SECRET_ngusb1ht}}";
        let wrong_password = "{{SECRET_61k37b3e}}";
        let pfx = make_pfx(
            &dir,
            "AliceWrongPw",
            "alice@example.com",
            "20250101000000Z",
            "20300101000000Z",
            real_password,
        );
        let config = SmimeConfig {
            pfx_path: Some(pfx),
            pfx_password_env: Some("EAS_TEST_CERTS_PFX_WRONG".to_string()),
            ..SmimeConfig::default()
        };
        let mut outcome = outcome_with_requested(
            &["alice@example.com"],
            vec![],
            &[("alice@example.com", "no ResolveRecipients response")],
        );
        apply_own_pfx_fallback(
            &mut outcome,
            "alice@example.com",
            &config,
            Some(wrong_password),
            &runner,
            fixed_now(),
        )
        .expect("fallback should not error");
        assert!(outcome.found.is_empty());
        let reason = &outcome.missing[0].reason;
        assert!(reason.contains("pfx fallback failed"), "reason={reason}");
        assert!(
            !reason.contains(wrong_password),
            "reason leaked wrong pfx password: {reason}"
        );
        assert!(
            !reason.contains(real_password),
            "reason leaked real pfx password: {reason}"
        );
        let cli_error = crate::certs_missing_error(&outcome).expect("missing CLI error");
        let cli_text = cli_error.to_string();
        assert!(!cli_text.contains(wrong_password), "{cli_text}");
        assert!(!cli_text.contains(real_password), "{cli_text}");

        // 密码环境变量未设置：保持 missing，追加可读原因且不泄露密码。
        let env_name = "EAS_TEST_CERTS_PFX_UNSET_5F3A";
        std::env::remove_var(env_name);
        let config = SmimeConfig {
            pfx_path: Some(dir.path("unused.p12")),
            pfx_password_env: Some(env_name.to_string()),
            ..SmimeConfig::default()
        };
        let mut outcome = outcome_with_requested(
            &["alice@example.com"],
            vec![],
            &[("alice@example.com", "no ResolveRecipients response")],
        );
        apply_own_pfx_fallback(
            &mut outcome,
            "alice@example.com",
            &config,
            None,
            &runner,
            fixed_now(),
        )
        .expect("unset env should not error");
        assert!(outcome.found.is_empty());
        let reason = &outcome.missing[0].reason;
        assert!(
            reason.contains("pfx fallback unavailable"),
            "reason={reason}"
        );
        assert!(reason.contains(env_name), "reason={reason}");
        assert!(!reason.contains(real_password), "reason={reason}");
        assert!(!reason.contains(wrong_password), "reason={reason}");
    }
}
