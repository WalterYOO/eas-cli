//! HTTP 传输（DESIGN.md §4.1）：POST/OPTIONS、headers、Basic auth、幂等重试。
//!
//! - 业务命令：`POST https://{server}/Microsoft-Server-ActiveSync?Cmd=...&User=...&DeviceId=...&DeviceType=...`
//! - `OPTIONS`：同 base URL，无 Authorization、无 body，用于探测协议版本/命令集。
//! - 密码与 `Authorization` 不进入 Debug/错误信息；错误中的响应体摘要已脱敏并截断。
//! - 仅幂等命令（`FolderSync`/`Sync`/`ItemOperations`/`OPTIONS`）在 5xx 或网络错误时
//!   做指数退避重试，最多重试 `max_retries` 次（默认 3 次，即最多 4 次请求）。
//! - 不跟随 HTTP 重定向（`redirects(0)`）：EAS POST 业务命令被 3xx 改写成 GET/丢 body 是错误语义，
//!   3xx 一律返回 `Error::Protocol`；普通 `post` 保留脱敏后的 Location，敏感请求
//!   （`SendMail`、`post_without_response_snippet`）不回显响应体摘要或 Location。

use std::fmt;
use std::io::Read;
use std::time::Duration;

use base64::Engine;

use crate::config::AccountConfig;
use crate::error::{Error, Result};

pub const EAS_URI_PATH: &str = "/Microsoft-Server-ActiveSync";
pub const PROTOCOL_VERSION: &str = "12.0";
/// P14 MIME Fetch 响应原始字节上限（64 MiB，与 `item_ops::MAX_MIME_FETCH_BYTES` 同值）。
pub const MAX_MIME_FETCH_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// EAS 命令传输抽象：service 层只依赖此 trait，便于离线 mock 测试。
pub trait CommandTransport {
    /// POST 一个 EAS 命令；`idempotent == false` 时不得自动重试。
    fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>>;

    /// POST 一个请求体可能包含邮件/草稿正文等敏感内容的 EAS 命令。
    ///
    /// 实现不得把服务端响应体摘要或 3xx `Location` 头拼入错误（仍保留 HTTP
    /// 状态码、错误分类、重定向不跟随与重试语义）。默认委托 [`post`](Self::post)，
    /// 便于离线 mock 无需逐一实现。
    fn post_without_response_snippet(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
    ) -> Result<Vec<u8>> {
        self.post(cmd, body, idempotent)
    }

    /// POST 一个响应体有上限的 EAS 命令（P14 MIME Fetch）。
    ///
    /// `Transport` 覆盖实现会在读取 body 前预检 `Content-Length` 并限长读取；
    /// 默认实现回退到 [`post`](Self::post) 后检查长度，便于现有 mock 直接沿用。
    /// 超限返回致命 [`Error::Protocol`]（不重试）。
    fn post_limited(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
        max_response_bytes: usize,
    ) -> Result<Vec<u8>> {
        let response = self.post(cmd, body, idempotent)?;
        if response.len() > max_response_bytes {
            return Err(Error::Protocol(format!(
                "HTTP response exceeds maximum allowed size of {max_response_bytes} bytes"
            )));
        }
        Ok(response)
    }
}

impl CommandTransport for Transport {
    fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
        Transport::post(self, cmd, body, idempotent)
    }

    fn post_without_response_snippet(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
    ) -> Result<Vec<u8>> {
        Transport::post_without_response_snippet(self, cmd, body, idempotent)
    }

    fn post_limited(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
        max_response_bytes: usize,
    ) -> Result<Vec<u8>> {
        Transport::post_limited(self, cmd, body, idempotent, max_response_bytes)
    }
}

/// raw MIME 发信传输抽象：service 层只依赖此 trait，便于离线 mock 测试。
pub trait RawMailTransport {
    /// 通过 `Cmd=SendMail` 发送完整 raw MIME；实现不得自动重试。
    fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()>;
}

impl RawMailTransport for Transport {
    fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
        Transport::send_mail(self, raw_mime, save_in_sent_items)
    }
}
pub const WBXML_CONTENT_TYPE: &str = "application/vnd.ms-sync.wbxml";
/// `SendMail` 的 raw MIME Content-Type。
pub const RFC822_CONTENT_TYPE: &str = "message/rfc822";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_MAX_RETRIES: u32 = 3;
pub const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(500);
/// 错误响应体最多读取的字节数（先完整读取到上限，再脱敏，最后截断显示）。
const ERROR_BODY_READ_LIMIT: usize = 1024 * 1024;
/// 错误信息中响应摘要的最大字符数（脱敏后再截断）。
const ERROR_SNIPPET_LIMIT: usize = 256;

/// URL scheme；生产只用 HTTPS，HTTP 仅供 127.0.0.1 mock server 测试。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Https,
    #[cfg(test)]
    Http,
}

impl Scheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Https => "https",
            #[cfg(test)]
            Self::Http => "http",
        }
    }
}

/// 传输配置。`Debug` 对密码脱敏。
#[derive(Clone)]
pub struct TransportConfig {
    pub server: String,
    pub email: String,
    pub password: String,
    pub device_id: String,
    pub device_type: String,
    pub scheme: Scheme,
    pub timeout: Duration,
    /// 幂等命令失败后的最大重试次数（不含首次请求）。
    pub max_retries: u32,
    /// 指数退避基数：第 n 次重试前等待 `retry_backoff * 2^n`。
    pub retry_backoff: Duration,
}

impl TransportConfig {
    pub fn new(
        server: impl Into<String>,
        email: impl Into<String>,
        password: impl Into<String>,
        device_id: impl Into<String>,
        device_type: impl Into<String>,
    ) -> Self {
        Self {
            server: server.into(),
            email: email.into(),
            password: password.into(),
            device_id: device_id.into(),
            device_type: device_type.into(),
            scheme: Scheme::Https,
            timeout: DEFAULT_TIMEOUT,
            max_retries: DEFAULT_MAX_RETRIES,
            retry_backoff: DEFAULT_RETRY_BACKOFF,
        }
    }

    /// 由已登录账号配置构造默认传输配置。
    pub fn from_account(account: &AccountConfig, password: &str) -> Self {
        Self::new(
            account.server.clone(),
            account.email.clone(),
            password,
            account.device_id.clone(),
            account.device_type.clone(),
        )
    }

    #[cfg(test)]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[cfg(test)]
    pub fn with_retry(mut self, max_retries: u32, retry_backoff: Duration) -> Self {
        self.max_retries = max_retries;
        self.retry_backoff = retry_backoff;
        self
    }

    #[cfg(test)]
    pub fn with_scheme(mut self, scheme: Scheme) -> Self {
        self.scheme = scheme;
        self
    }
}

impl fmt::Debug for TransportConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportConfig")
            .field("server", &self.server)
            .field("email", &self.email)
            .field("password", &"<redacted>")
            .field("device_id", &self.device_id)
            .field("device_type", &self.device_type)
            .field("scheme", &self.scheme)
            .field("timeout", &self.timeout)
            .field("max_retries", &self.max_retries)
            .field("retry_backoff", &self.retry_backoff)
            .finish()
    }
}

/// `OPTIONS` 响应头里与本客户端相关的信息（仅供测试/诊断）。
#[cfg(test)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServerOptions {
    pub status: u16,
    /// `MS-ASProtocolVersions` 头，逗号分隔。
    pub protocol_versions: Vec<String>,
    /// `MS-ASProtocolCommands` 头，逗号分隔。
    pub commands: Vec<String>,
}

/// EAS HTTP 传输客户端（阻塞式，ureq）。`Debug` 脱敏。
pub struct Transport {
    config: TransportConfig,
    base_url: String,
    agent: ureq::Agent,
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transport")
            .field("config", &self.config)
            .field("base_url", &self.base_url)
            .finish()
    }
}

enum AttemptError {
    /// 5xx 或网络错误：幂等命令可重试。
    Retryable(Error),
    /// 4xx / 认证失败：不重试。
    Fatal(Error),
}

impl Transport {
    pub fn new(config: TransportConfig) -> Self {
        // 禁用自动重定向：对 EAS 业务 POST，301/302/303 会被改写成 GET 并丢 body。
        let agent = ureq::AgentBuilder::new()
            .timeout(config.timeout)
            .redirects(0)
            .build();
        let base_url = format!(
            "{}://{}{}",
            config.scheme.as_str(),
            config.server,
            EAS_URI_PATH
        );
        Self {
            config,
            base_url,
            agent,
        }
    }

    #[cfg(test)]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// POST 一个 EAS 命令。
    ///
    /// `idempotent == false`（如 `SendMail`）不自动重试，避免重复副作用。
    ///
    /// 错误约定：5xx 在幂等重试耗尽后归为 [`Error::Protocol`]（进程退出码 5，按服务器/协议错误处理）；
    /// 网络错误/超时耗尽才归为 [`Error::Network`]（进程退出码 4）。3xx 不跟随，归为 [`Error::Protocol`]。
    pub fn post(&self, cmd: &str, body: &[u8], idempotent: bool) -> Result<Vec<u8>> {
        self.post_inner(cmd, body, idempotent, true)
    }

    /// 同 [`post`](Self::post)，但出错时不读取/回显服务端响应体摘要或 3xx `Location`。
    ///
    /// 用于请求体承载邮件或草稿正文的命令（`Sync` Add/Delete/bootstrap、
    /// `ResolveRecipients` 等），避免服务端通过错误响应体或重定向 `Location`
    /// 回显正文或收件人地址。HTTP 状态码、错误分类、3xx 不跟随、重试与幂等语义
    /// 保持不变。
    pub fn post_without_response_snippet(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
    ) -> Result<Vec<u8>> {
        self.post_inner(cmd, body, idempotent, false)
    }

    /// 同 [`post`](Self::post)，但限制成功响应体最大字节数。
    ///
    /// 成功响应读取前先检查 `Content-Length`（可解析且超限时立即返回致命
    /// [`Error::Protocol`]，不读取 body、不重试）；读取时最多读 `max + 1` 字节，
    /// 超过上限返回致命 [`Error::Protocol`]（不重试、错误不含响应内容/头值）。
    /// 轮询/幂等重试与错误分类语义与 `post` 一致；错误响应不含响应体摘要。
    pub fn post_limited(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
        max_response_bytes: usize,
    ) -> Result<Vec<u8>> {
        let url = self.post_url(cmd);
        let authorization = self.authorization_header();
        let attempts = if idempotent {
            self.config.max_retries.saturating_add(1)
        } else {
            1
        };
        let mut last_error: Option<Error> = None;
        for attempt in 0..attempts {
            match self.attempt_post_limited(&url, &authorization, body, max_response_bytes) {
                Ok(response_body) => return Ok(response_body),
                Err(AttemptError::Fatal(err)) => return Err(err),
                Err(AttemptError::Retryable(err)) => {
                    last_error = Some(err);
                    if attempt + 1 < attempts {
                        sleep_backoff(self.config.retry_backoff, attempt);
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| Error::Network("HTTP request failed".to_string())))
    }

    fn attempt_post_limited(
        &self,
        url: &str,
        authorization: &str,
        body: &[u8],
        max_response_bytes: usize,
    ) -> std::result::Result<Vec<u8>, AttemptError> {
        let secrets = self.secrets(Some(authorization));
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let result = self
            .agent
            .post(url)
            .set("Authorization", authorization)
            .set("Content-Type", WBXML_CONTENT_TYPE)
            .set("MS-ASProtocolVersion", PROTOCOL_VERSION)
            .send_bytes(body);

        match result {
            Ok(response) => {
                let status = response.status();
                if (200..300).contains(&status) {
                    let too_large = || {
                        AttemptError::Fatal(Error::Protocol(format!(
                            "HTTP response exceeds maximum allowed size of {max_response_bytes} bytes"
                        )))
                    };
                    if let Some(length) = response
                        .header("Content-Length")
                        .and_then(|value| value.trim().parse::<u64>().ok())
                    {
                        if length > max_response_bytes as u64 {
                            return Err(too_large());
                        }
                    }
                    let mut buffer = Vec::new();
                    let limit = (max_response_bytes as u64).saturating_add(1);
                    response
                        .into_reader()
                        .take(limit)
                        .read_to_end(&mut buffer)
                        .map_err(|err| {
                            AttemptError::Retryable(Error::Network(format!(
                                "failed to read HTTP response body: {err}"
                            )))
                        })?;
                    if buffer.len() > max_response_bytes {
                        return Err(too_large());
                    }
                    Ok(buffer)
                } else {
                    Err(response_to_attempt_error(
                        status,
                        response,
                        &secret_refs,
                        false,
                    ))
                }
            }
            Err(ureq::Error::Status(status, response)) => Err(response_to_attempt_error(
                status,
                response,
                &secret_refs,
                false,
            )),
            Err(ureq::Error::Transport(transport)) => {
                let message =
                    sanitize_text(&transport.to_string(), &secret_refs, ERROR_SNIPPET_LIMIT);
                Err(AttemptError::Retryable(Error::Network(format!(
                    "HTTP request failed: {message}"
                ))))
            }
        }
    }

    fn post_inner(
        &self,
        cmd: &str,
        body: &[u8],
        idempotent: bool,
        include_snippet: bool,
    ) -> Result<Vec<u8>> {
        let url = self.post_url(cmd);
        let authorization = self.authorization_header();
        let attempts = if idempotent {
            self.config.max_retries.saturating_add(1)
        } else {
            1
        };

        let mut last_error: Option<Error> = None;
        for attempt in 0..attempts {
            match self.attempt_post(&url, &authorization, body, include_snippet) {
                Ok(response_body) => return Ok(response_body),
                Err(AttemptError::Fatal(err)) => return Err(err),
                Err(AttemptError::Retryable(err)) => {
                    last_error = Some(err);
                    if attempt + 1 < attempts {
                        sleep_backoff(self.config.retry_backoff, attempt);
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| Error::Network("HTTP request failed".to_string())))
    }

    /// `SendMail`：以 raw MIME（`Content-Type: message/rfc822`）发送邮件（DESIGN.md §4.1 / §4.3）。
    ///
    /// - URL 查询串在 `DeviceType` 之后追加 `SaveInSentItems=1`（仅在 `save_in_sent_items == true` 时）；
    /// - **不自动重试**：SendMail 非幂等，只发起一次请求；
    /// - 成功判据：HTTP 200（空/非空响应 body 都视为成功，body 不读取展示）；
    /// - 3xx 不跟随且不回显 `Location`；4xx/5xx/3xx 均不读取响应体摘要，只保留
    ///   HTTP 状态码与 [`Error::Protocol`]/[`Error::Auth`] 分类。
    pub fn send_mail(&self, raw_mime: &[u8], save_in_sent_items: bool) -> Result<()> {
        let mut url = self.post_url("SendMail");
        if save_in_sent_items {
            url.push_str("&SaveInSentItems=1");
        }
        let authorization = self.authorization_header();
        self.attempt_send_mail(&url, &authorization, raw_mime)
            .map_err(attempt_error_to_error)
    }

    /// 发送 HTTP `OPTIONS`（无 Authorization、无 body），返回协议版本/命令集信息。
    #[cfg(test)]
    pub fn options(&self) -> Result<ServerOptions> {
        let attempts = self.config.max_retries.saturating_add(1);
        let mut last_error: Option<Error> = None;
        for attempt in 0..attempts {
            match self.attempt_options() {
                Ok(options) => return Ok(options),
                Err(AttemptError::Fatal(err)) => return Err(err),
                Err(AttemptError::Retryable(err)) => {
                    last_error = Some(err);
                    if attempt + 1 < attempts {
                        sleep_backoff(self.config.retry_backoff, attempt);
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| Error::Network("OPTIONS request failed".to_string())))
    }

    fn post_url(&self, cmd: &str) -> String {
        format!(
            "{}?Cmd={}&User={}&DeviceId={}&DeviceType={}",
            self.base_url,
            percent_encode(cmd),
            percent_encode(&self.config.email),
            percent_encode(&self.config.device_id),
            percent_encode(&self.config.device_type),
        )
    }

    fn basic_token(&self) -> String {
        let credentials = format!("{}:{}", self.config.email, self.config.password);
        base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())
    }

    fn authorization_header(&self) -> String {
        format!("Basic {}", self.basic_token())
    }

    /// 需要从错误输出/响应摘要中抹掉的敏感串：密码、base64 凭据 token（不带 `Basic ` 前缀，
    /// 防止服务器回显裸 token）、以及完整 `Authorization` 头值（若传入）。
    fn secrets(&self, authorization: Option<&str>) -> Vec<String> {
        let mut secrets = vec![self.config.password.clone(), self.basic_token()];
        if let Some(authorization) = authorization {
            if !authorization.is_empty() {
                secrets.push(authorization.to_string());
            }
        }
        secrets
    }

    fn attempt_post(
        &self,
        url: &str,
        authorization: &str,
        body: &[u8],
        include_snippet: bool,
    ) -> std::result::Result<Vec<u8>, AttemptError> {
        let secrets = self.secrets(Some(authorization));
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let result = self
            .agent
            .post(url)
            .set("Authorization", authorization)
            .set("Content-Type", WBXML_CONTENT_TYPE)
            .set("MS-ASProtocolVersion", PROTOCOL_VERSION)
            .send_bytes(body);

        match result {
            Ok(response) => {
                let status = response.status();
                if (200..300).contains(&status) {
                    let mut buffer = Vec::new();
                    response
                        .into_reader()
                        .read_to_end(&mut buffer)
                        .map_err(|err| {
                            AttemptError::Retryable(Error::Network(format!(
                                "failed to read HTTP response body: {err}"
                            )))
                        })?;
                    Ok(buffer)
                } else {
                    Err(response_to_attempt_error(
                        status,
                        response,
                        &secret_refs,
                        include_snippet,
                    ))
                }
            }
            Err(ureq::Error::Status(status, response)) => Err(response_to_attempt_error(
                status,
                response,
                &secret_refs,
                include_snippet,
            )),
            Err(ureq::Error::Transport(transport)) => {
                let message =
                    sanitize_text(&transport.to_string(), &secret_refs, ERROR_SNIPPET_LIMIT);
                Err(AttemptError::Retryable(Error::Network(format!(
                    "HTTP request failed: {message}"
                ))))
            }
        }
    }

    fn attempt_send_mail(
        &self,
        url: &str,
        authorization: &str,
        raw_mime: &[u8],
    ) -> std::result::Result<(), AttemptError> {
        let secrets = self.secrets(Some(authorization));
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let result = self
            .agent
            .post(url)
            .set("Authorization", authorization)
            .set("Content-Type", RFC822_CONTENT_TYPE)
            .set("MS-ASProtocolVersion", PROTOCOL_VERSION)
            .send_bytes(raw_mime);

        match result {
            Ok(response) => {
                let status = response.status();
                if status == 200 {
                    // 成功判据是 HTTP 200；响应 body 不参与结果也不打印，读掉以便连接复用。
                    let _ = std::io::copy(&mut response.into_reader(), &mut std::io::sink());
                    Ok(())
                } else {
                    Err(response_to_attempt_error(
                        status,
                        response,
                        &secret_refs,
                        false,
                    ))
                }
            }
            Err(ureq::Error::Status(status, response)) => Err(response_to_attempt_error(
                status,
                response,
                &secret_refs,
                false,
            )),
            Err(ureq::Error::Transport(transport)) => {
                let message =
                    sanitize_text(&transport.to_string(), &secret_refs, ERROR_SNIPPET_LIMIT);
                Err(AttemptError::Fatal(Error::Network(format!(
                    "SendMail request failed: {message}"
                ))))
            }
        }
    }

    #[cfg(test)]
    fn attempt_options(&self) -> std::result::Result<ServerOptions, AttemptError> {
        let secrets = self.secrets(None);
        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        match self.agent.request("OPTIONS", &self.base_url).call() {
            Ok(response) => {
                let status = response.status();
                if (200..300).contains(&status) {
                    let protocol_versions =
                        split_header_values(response.all("MS-ASProtocolVersions"));
                    let commands = split_header_values(response.all("MS-ASProtocolCommands"));
                    Ok(ServerOptions {
                        status,
                        protocol_versions,
                        commands,
                    })
                } else {
                    Err(response_to_attempt_error(
                        status,
                        response,
                        &secret_refs,
                        true,
                    ))
                }
            }
            Err(ureq::Error::Status(status, response)) => Err(response_to_attempt_error(
                status,
                response,
                &secret_refs,
                true,
            )),
            Err(ureq::Error::Transport(transport)) => {
                let message =
                    sanitize_text(&transport.to_string(), &secret_refs, ERROR_SNIPPET_LIMIT);
                Err(AttemptError::Retryable(Error::Network(format!(
                    "OPTIONS request failed: {message}"
                ))))
            }
        }
    }
}

/// `SendMail` 不重试：无论可重试/致命分类，都直接把底层 [`Error`] 返回给调用方。
fn attempt_error_to_error(err: AttemptError) -> Error {
    match err {
        AttemptError::Fatal(error) | AttemptError::Retryable(error) => error,
    }
}

/// 把非 2xx 响应转成错误：3xx 不自动跟随（重定向对 EAS POST 语义不成立），
/// 其余交给 [`classify_http_status`]。
///
/// `include_snippet == false`（敏感请求）时不读取响应体摘要，3xx 也不读取/拼接
/// `Location` 头，避免 URL 编码的正文或隐藏 Bcc 经重定向地址回显；仍保留 HTTP
/// 状态码、错误分类与 `redirect not followed` 语义。普通路径继续保留脱敏后的
/// `Location` 与响应摘要。
fn response_to_attempt_error(
    status: u16,
    response: ureq::Response,
    secrets: &[&str],
    include_snippet: bool,
) -> AttemptError {
    if (300..400).contains(&status) {
        if !include_snippet {
            return AttemptError::Fatal(map_redirect_status(status, None, ""));
        }
        let location = response
            .header("Location")
            .map(|value| sanitize_text(value, secrets, ERROR_SNIPPET_LIMIT));
        let snippet = response_snippet(response, secrets);
        return AttemptError::Fatal(map_redirect_status(status, location.as_deref(), &snippet));
    }
    let snippet = if include_snippet {
        response_snippet(response, secrets)
    } else {
        String::new()
    };
    classify_http_status(status, &snippet)
}

/// 纯函数：3xx 重定向（客户端不跟随）→ [`Error::Protocol`]，含状态码；`location` 与
/// `snippet` 仅普通诊断路径传入，敏感请求路径传 `None`/空串以避免回显。
pub fn map_redirect_status(status: u16, location: Option<&str>, snippet: &str) -> Error {
    let mut details = Vec::new();
    if let Some(location) = location.filter(|value| !value.is_empty()) {
        details.push(format!("Location: {location}"));
    }
    if !snippet.is_empty() {
        details.push(snippet.to_string());
    }
    let suffix = if details.is_empty() {
        String::new()
    } else {
        format!(": {}", details.join("; "))
    };
    Error::Protocol(format!("HTTP {status} redirect not followed{suffix}"))
}

/// HTTP 状态码 → 错误：401/403 → Auth；其余非 2xx → Protocol（5xx 由调用方决定重试）。
///
/// 约定：5xx 仅标记为可重试；幂等重试耗尽后仍返回此处构造的 [`Error::Protocol`]
/// （退出码 5，服务器/协议错误），不是 [`Error::Network`]（退出码 4）。
fn classify_http_status(status: u16, snippet: &str) -> AttemptError {
    let error = map_http_status(status, snippet);
    if status >= 500 {
        AttemptError::Retryable(error)
    } else {
        AttemptError::Fatal(error)
    }
}

/// 纯函数：HTTP 状态码 + 已脱敏响应摘要 → [`Error`]。
pub fn map_http_status(status: u16, snippet: &str) -> Error {
    let suffix = if snippet.is_empty() {
        String::new()
    } else {
        format!(": {snippet}")
    };
    if status == 401 || status == 403 {
        Error::Auth(format!(
            "HTTP {status} authentication rejected by EAS server{suffix}"
        ))
    } else {
        Error::Protocol(format!("HTTP {status} from EAS server{suffix}"))
    }
}

/// 读取错误响应体（最多 [`ERROR_BODY_READ_LIMIT`] 字节），对完整内容脱敏后再截断显示。
///
/// 先脱敏再截断，避免密码/Authorization token 跨截断边界时漏出半截片段。
fn response_snippet(response: ureq::Response, secrets: &[&str]) -> String {
    let mut buffer = Vec::new();
    let _ = response
        .into_reader()
        .take(ERROR_BODY_READ_LIMIT as u64)
        .read_to_end(&mut buffer);
    sanitize_text(
        &String::from_utf8_lossy(&buffer),
        secrets,
        ERROR_SNIPPET_LIMIT,
    )
}

/// 脱敏 + 清理控制字符 + 截断（按字符数）。
///
/// 除了显式传入的密码/Authorization token（含裸 base64 token）与认证头的值，
/// 还会抹掉响应摘要里可能回显的 `Authorization` 字样与任意 `Basic <token>` 形式凭据；
/// 脱敏之后再按字符数截断，避免敏感串跨截断边界漏出半截。
pub fn sanitize_text(text: &str, secrets: &[&str], max_chars: usize) -> String {
    let mut cleaned = text.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret, "***");
        }
    }
    let cleaned = redact_basic_credentials(&cleaned);
    let cleaned = replace_case_insensitive(&cleaned, "authorization", "***");
    let normalized: String = cleaned
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = normalized.trim();
    if trimmed.chars().count() > max_chars {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push_str("...");
        out
    } else {
        trimmed.to_string()
    }
}

fn replace_case_insensitive(text: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let lower_text = text.to_ascii_lowercase();
    let lower_needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(offset) = lower_text[cursor..].find(&lower_needle) {
        let start = cursor + offset;
        out.push_str(&text[cursor..start]);
        out.push_str(replacement);
        cursor = start + lower_needle.len();
    }
    out.push_str(&text[cursor..]);
    out
}

fn redact_basic_credentials(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if lower[index..].starts_with("basic ") {
            let token_start = index + "basic ".len();
            let token_end = text[token_start..]
                .find(char::is_whitespace)
                .map(|offset| token_start + offset)
                .unwrap_or(text.len());
            out.push_str("***");
            index = token_end;
        } else {
            let ch = text[index..].chars().next().expect("char boundary");
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

/// 按 RFC 3986 unreserved 之外全部百分号编码（`@` → `%40`，空格 → `%20`）。
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

#[cfg(test)]
fn split_header_values(values: Vec<&str>) -> Vec<String> {
    values
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn retry_delay(base: Duration, attempt: u32) -> Duration {
    let factor = 1u32.checked_shl(attempt.min(30)).unwrap_or(u32::MAX);
    base.saturating_mul(factor)
}

fn sleep_backoff(base: Duration, attempt: u32) {
    let delay = retry_delay(base, attempt);
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
}

/// 测试共享的 127.0.0.1 极简 HTTP/1.1 mock server（仅 `#[cfg(test)]` 编译）。
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    #[derive(Debug, Clone)]
    pub(crate) struct RecordedRequest {
        pub(crate) method: String,
        pub(crate) target: String,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
    }

    impl RecordedRequest {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    #[derive(Clone)]
    pub(crate) struct MockResponse {
        pub(crate) status: u16,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: Vec<u8>,
        pub(crate) delay: Duration,
    }

    impl MockResponse {
        pub(crate) fn ok(body: impl Into<Vec<u8>>) -> Self {
            Self {
                status: 200,
                headers: Vec::new(),
                body: body.into(),
                delay: Duration::ZERO,
            }
        }

        pub(crate) fn status(status: u16, body: impl Into<Vec<u8>>) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: body.into(),
                delay: Duration::ZERO,
            }
        }

        pub(crate) fn header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }

        pub(crate) fn delay(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }
    }

    /// 仅监听 127.0.0.1 的极简 HTTP/1.1 mock server（测试用）。
    pub(crate) struct MockServer {
        addr: SocketAddr,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockServer {
        pub(crate) fn start(responses: Vec<MockResponse>) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock server");
            listener
                .set_nonblocking(true)
                .expect("set nonblocking listener");
            let addr = listener.local_addr().expect("local addr");
            let responses = Arc::new(Mutex::new(VecDeque::from(responses)));
            let requests: Arc<Mutex<Vec<RecordedRequest>>> = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));

            let requests_for_thread = Arc::clone(&requests);
            let stop_for_thread = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !stop_for_thread.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let responses = Arc::clone(&responses);
                            let requests = Arc::clone(&requests_for_thread);
                            thread::spawn(move || {
                                handle_connection(stream, responses, requests);
                            });
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                addr,
                requests,
                stop,
                handle: Some(handle),
            }
        }

        pub(crate) fn host(&self) -> String {
            self.addr.to_string()
        }

        pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().expect("lock requests").clone()
        }

        pub(crate) fn request_count(&self) -> usize {
            self.requests.lock().expect("lock requests").len()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn handle_connection(
        stream: TcpStream,
        responses: Arc<Mutex<VecDeque<MockResponse>>>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
    ) {
        // macOS 上 accept 出来的 socket 可能继承 listener 的非阻塞状态；显式切回阻塞，
        // 避免并行测试负载下 read_line 立即返回 WouldBlock 导致连接被提前关闭。
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let mut writer = match stream.try_clone() {
            Ok(clone) => clone,
            Err(_) => return,
        };
        let mut reader = BufReader::new(stream);

        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let parts: Vec<&str> = request_line
            .trim_end_matches(['\r', '\n'])
            .split_whitespace()
            .collect();
        if parts.len() < 2 {
            return;
        }
        let method = parts[0].to_string();
        let target = parts[1].to_string();

        let mut headers = Vec::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_string();
                let value = value.trim().to_string();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }

        let mut body = vec![0u8; content_length];
        if content_length > 0 && reader.read_exact(&mut body).is_err() {
            return;
        }

        requests
            .lock()
            .expect("lock requests")
            .push(RecordedRequest {
                method,
                target,
                headers,
                body,
            });

        let response = responses
            .lock()
            .expect("lock responses")
            .pop_front()
            .unwrap_or_else(|| MockResponse::status(500, b"no scripted response".to_vec()));

        if !response.delay.is_zero() {
            thread::sleep(response.delay);
        }

        let reason = match response.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            500 => "Internal Server Error",
            503 => "Service Unavailable",
            _ => "Status",
        };
        let mut raw = format!("HTTP/1.1 {} {}\r\n", response.status, reason);
        for (name, value) in &response.headers {
            raw.push_str(&format!("{name}: {value}\r\n"));
        }
        raw.push_str(&format!(
            "Content-Length: {}\r\nConnection: close\r\n\r\n",
            response.body.len()
        ));
        let _ = writer.write_all(raw.as_bytes());
        let _ = writer.write_all(&response.body);
        let _ = writer.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::net::TcpListener;

    const TEST_EMAIL: &str = "alice@example.com";
    const TEST_PASSWORD: &str = "fake-pass-123";
    const TEST_DEVICE_ID: &str = "eascli-3f9a2c1d";
    const TEST_DEVICE_TYPE: &str = "eascli";

    fn test_transport(server: &MockServer, timeout: Duration, max_retries: u32) -> Transport {
        Transport::new(
            TransportConfig::new(
                server.host(),
                TEST_EMAIL,
                TEST_PASSWORD,
                TEST_DEVICE_ID,
                TEST_DEVICE_TYPE,
            )
            .with_scheme(Scheme::Http)
            .with_timeout(timeout)
            .with_retry(max_retries, Duration::ZERO),
        )
    }

    fn expected_auth() -> String {
        let credentials = format!("{TEST_EMAIL}:{TEST_PASSWORD}");
        format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())
        )
    }

    #[test]
    fn percent_encode_escapes_query_values() {
        assert_eq!(
            percent_encode("alice+tag@example.com"),
            "alice%2Btag%40example.com"
        );
        assert_eq!(percent_encode("a b/c?d=e&f"), "a%20b%2Fc%3Fd%3De%26f");
        assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
        assert_eq!(percent_encode("用户"), "%E7%94%A8%E6%88%B7");
    }

    #[test]
    fn post_builds_expected_method_path_query_headers_and_body() {
        let server = MockServer::start(vec![MockResponse::ok(vec![0x03, 0x01, 0x6A, 0x00])]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);
        let request_body = vec![0x03, 0x01, 0x6A, 0x00, 0x45, 0x01];

        let response = transport
            .post("FolderSync", &request_body, true)
            .expect("post ok");
        assert_eq!(response, vec![0x03, 0x01, 0x6A, 0x00]);

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.target,
            "/Microsoft-Server-ActiveSync?Cmd=FolderSync&User=alice%40example.com&DeviceId=eascli-3f9a2c1d&DeviceType=eascli"
        );
        let auth = expected_auth();
        assert_eq!(request.header("Authorization"), Some(auth.as_str()));
        assert_eq!(
            request.header("Content-Type"),
            Some("application/vnd.ms-sync.wbxml")
        );
        assert_eq!(request.header("MS-ASProtocolVersion"), Some("12.0"));
        assert_eq!(request.body, request_body);
    }

    #[test]
    fn post_url_encodes_query_parameters() {
        let server = MockServer::start(vec![MockResponse::ok(Vec::new())]);
        let transport = Transport::new(
            TransportConfig::new(
                server.host(),
                "alice+tag@example.com",
                TEST_PASSWORD,
                "easy id",
                "type&x",
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_secs(2))
            .with_retry(0, Duration::ZERO),
        );
        transport.post("Folder Sync", b"", false).expect("post ok");
        let requests = server.requests();
        assert_eq!(
            requests[0].target,
            "/Microsoft-Server-ActiveSync?Cmd=Folder%20Sync&User=alice%2Btag%40example.com&DeviceId=easy%20id&DeviceType=type%26x"
        );
    }

    #[test]
    fn http_401_and_403_map_to_auth_errors_without_secrets() {
        let auth = expected_auth();
        let leaked_body = format!("denied password={TEST_PASSWORD} auth={auth} Authorization");
        let server = MockServer::start(vec![
            MockResponse::status(401, leaked_body.clone()),
            MockResponse::status(403, leaked_body.clone()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        for _ in 0..2 {
            let err = transport.post("FolderSync", b"x", true).unwrap_err();
            assert!(matches!(err, Error::Auth(_)), "expected Auth, got {err:?}");
            let message = err.to_string();
            assert!(message.contains("401") || message.contains("403"));
            assert!(!message.contains(TEST_PASSWORD));
            assert!(!message.contains(&auth));
            assert!(!message.contains("Basic "));
            assert!(!message.contains("Authorization"));
            assert!(message.contains("***"));
        }
        assert_eq!(server.request_count(), 2);
    }

    #[test]
    fn http_4xx_maps_to_protocol_with_status_and_snippet() {
        let server = MockServer::start(vec![
            MockResponse::status(400, format!("bad request secret={TEST_PASSWORD}")),
            MockResponse::status(404, "not found"),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.post("FolderSync", b"x", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("400"));
        assert!(message.contains("bad request"));
        assert!(!message.contains(TEST_PASSWORD));
        assert!(message.contains("***"));

        let err = transport.post("FolderSync", b"x", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("404"));
        assert!(err.to_string().contains("not found"));
        // 4xx 不重试
        assert_eq!(server.request_count(), 2);
    }

    #[test]
    fn http_5xx_retries_idempotent_until_success() {
        let server = MockServer::start(vec![
            MockResponse::status(500, "err1"),
            MockResponse::status(503, "err2"),
            MockResponse::status(500, "err3"),
            MockResponse::ok(vec![0xAA, 0xBB]),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let response = transport.post("FolderSync", b"x", true).expect("retry ok");
        assert_eq!(response, vec![0xAA, 0xBB]);
        assert_eq!(server.request_count(), 4);
    }

    #[test]
    fn http_5xx_gives_up_after_max_retries() {
        let server = MockServer::start(vec![
            MockResponse::status(500, "e1"),
            MockResponse::status(500, "e2"),
            MockResponse::status(500, "e3"),
            MockResponse::status(500, "e4"),
            MockResponse::ok(Vec::new()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.post("FolderSync", b"x", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert!(err.to_string().contains("500"));
        // 首次 + 3 次重试 = 4 次请求
        assert_eq!(server.request_count(), 4);
    }

    #[test]
    fn non_idempotent_post_does_not_retry() {
        let server = MockServer::start(vec![
            MockResponse::status(500, "err"),
            MockResponse::ok(vec![1, 2, 3]),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.post("SendMail", b"raw mime", false).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)));
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn post_without_response_snippet_omits_body_but_keeps_status_and_retry_semantics() {
        let server = MockServer::start(vec![
            MockResponse::status(500, "echoed response body"),
            MockResponse::ok(vec![0x07]),
            MockResponse::status(400, "echoed response body 400"),
            MockResponse::status(302, "echoed redirect body").header("Location", "/next"),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 1);

        // 幂等请求仍会对 5xx 重试；成功后返回响应体。
        let response = transport
            .post_without_response_snippet("Sync", b"sensitive request", true)
            .expect("retry ok");
        assert_eq!(response, vec![0x07]);
        assert_eq!(server.request_count(), 2);

        // 4xx 保留状态码与 Protocol 分类，但不回显响应体摘要。
        let err = transport
            .post_without_response_snippet("Sync", b"sensitive request", true)
            .unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("400"), "{message}");
        assert!(!message.contains("echoed response body"), "{message}");
        assert_eq!(server.request_count(), 3);

        // 3xx 不跟随，保留状态码与语义，但不回显 Location 或响应体摘要。
        let err = transport
            .post_without_response_snippet("Sync", b"sensitive request", false)
            .unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("302"), "{message}");
        assert!(message.contains("redirect not followed"), "{message}");
        assert!(!message.contains("Location"), "{message}");
        assert!(!message.contains("/next"), "{message}");
        assert!(!message.contains("echoed redirect body"), "{message}");
        assert_eq!(server.request_count(), 4);
    }

    #[test]
    fn send_mail_posts_raw_mime_with_save_in_sent_items() {
        let server = MockServer::start(vec![MockResponse::ok(Vec::new())]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);
        let raw =
            b"From: <alice@example.com>\r\nTo: <bob@example.com>\r\nSubject: hi\r\n\r\nhello\r\n"
                .to_vec();

        transport.send_mail(&raw, true).expect("send ok");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(
            request.target,
            "/Microsoft-Server-ActiveSync?Cmd=SendMail&User=alice%40example.com&DeviceId=eascli-3f9a2c1d&DeviceType=eascli&SaveInSentItems=1"
        );
        let auth = expected_auth();
        assert_eq!(request.header("Authorization"), Some(auth.as_str()));
        assert_eq!(request.header("Content-Type"), Some("message/rfc822"));
        assert_eq!(request.header("MS-ASProtocolVersion"), Some("12.0"));
        assert_eq!(request.body, raw);
    }

    #[test]
    fn send_mail_without_save_in_sent_items_omits_query_parameter() {
        let server = MockServer::start(vec![MockResponse::ok(Vec::new())]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        transport.send_mail(b"raw mime", false).expect("send ok");
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].target,
            "/Microsoft-Server-ActiveSync?Cmd=SendMail&User=alice%40example.com&DeviceId=eascli-3f9a2c1d&DeviceType=eascli"
        );
        assert!(!requests[0].target.contains("SaveInSentItems"));
        assert_eq!(requests[0].body, b"raw mime");
    }

    #[test]
    fn send_mail_accepts_http_200_with_non_empty_body() {
        let server = MockServer::start(vec![MockResponse::ok(
            b"<response>ignored</response>".to_vec(),
        )]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        transport.send_mail(b"raw mime", true).expect("200 ok");
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn send_mail_5xx_does_not_retry_and_omits_response_body() {
        let auth = expected_auth();
        let token = auth
            .strip_prefix("Basic ")
            .expect("basic auth prefix")
            .to_string();
        let leaked = format!("send failed secret={TEST_PASSWORD} auth={auth} token={token}");
        let server = MockServer::start(vec![
            MockResponse::status(500, leaked),
            MockResponse::ok(Vec::new()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.send_mail(b"raw mime", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("500"), "{message}");
        assert!(!message.contains("send failed"), "{message}");
        assert!(!message.contains("***"), "{message}");
        assert!(!message.contains(TEST_PASSWORD));
        assert!(!message.contains(&token));
        assert!(!message.contains("Basic "));
        assert!(!message.contains("Authorization"));
        assert_eq!(server.request_count(), 1, "SendMail must not retry");
    }

    #[test]
    fn send_mail_redirect_is_not_followed_and_omits_location() {
        let server = MockServer::start(vec![
            MockResponse::status(302, "moved").header("Location", "http://127.0.0.1/elsewhere"),
            MockResponse::ok(Vec::new()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.send_mail(b"raw mime", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("302"));
        assert!(message.contains("redirect not followed"));
        assert!(!message.contains("Location"), "{message}");
        assert!(!message.contains("moved"), "{message}");
        assert!(!message.contains("127.0.0.1/elsewhere"), "{message}");
        let requests = server.requests();
        assert_eq!(requests.len(), 1, "3xx must not be followed");
        assert!(requests[0].target.contains("Cmd=SendMail"));
        assert!(!requests[0].target.contains("/elsewhere"));
    }

    #[test]
    fn send_mail_302_with_sensitive_location_omits_location_and_body() {
        let location = "http://127.0.0.1/redirect?body=secret%09more&bcc=hidden%40example.com&raw=hidden@example.com";
        let server = MockServer::start(vec![
            MockResponse::status(302, "moved secret%09more").header("Location", location),
            MockResponse::ok(Vec::new()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.send_mail(b"raw mime", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("302"), "{message}");
        assert!(message.contains("redirect not followed"), "{message}");
        for forbidden in [
            "Location",
            "/redirect",
            "secret",
            "secret%09more",
            "secret%20body",
            "hidden",
            "hidden%40example.com",
            "hidden@example.com",
            "moved",
        ] {
            assert!(!message.contains(forbidden), "{forbidden}: {message}");
        }
        assert_eq!(
            server.request_count(),
            1,
            "3xx SendMail must not retry/follow"
        );
    }

    #[test]
    fn send_mail_401_maps_to_auth_error() {
        let server = MockServer::start(vec![MockResponse::status(401, "denied body")]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.send_mail(b"raw mime", true).unwrap_err();
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        assert!(err.to_string().contains("401"));
        assert!(!err.to_string().contains("denied body"));
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn connection_refused_maps_to_network() {
        // 绑定后立刻释放，得到一个大概率无人监听的本地端口。
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);

        let transport = Transport::new(
            TransportConfig::new(
                addr.to_string(),
                TEST_EMAIL,
                TEST_PASSWORD,
                TEST_DEVICE_ID,
                TEST_DEVICE_TYPE,
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_millis(500))
            .with_retry(0, Duration::ZERO),
        );
        let err = transport.post("FolderSync", b"x", false).unwrap_err();
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        assert!(!err.to_string().contains(TEST_PASSWORD));
        assert!(!err.to_string().contains(&expected_auth()));
    }

    #[test]
    fn timeout_maps_to_network() {
        let server = MockServer::start(vec![
            MockResponse::ok(Vec::new()).delay(Duration::from_millis(300))
        ]);
        let transport = test_transport(&server, Duration::from_millis(60), 0);
        let err = transport.post("FolderSync", b"x", false).unwrap_err();
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
    }

    #[test]
    fn idempotent_post_retries_on_timeout() {
        let server = MockServer::start(vec![
            MockResponse::ok(Vec::new()).delay(Duration::from_millis(250)),
            MockResponse::ok(Vec::new()).delay(Duration::from_millis(250)),
            MockResponse::ok(Vec::new()).delay(Duration::from_millis(250)),
            MockResponse::ok(vec![0x42]),
        ]);
        // 前 3 次都超时，第 4 次成功；用 retry_backoff=0 避免测试变慢。
        let transport = test_transport(&server, Duration::from_millis(60), 3);
        let response = transport.post("FolderSync", b"x", true).expect("retry ok");
        assert_eq!(response, vec![0x42]);
        assert_eq!(server.request_count(), 4);
    }

    #[test]
    fn options_sends_no_auth_and_parses_headers() {
        let server = MockServer::start(vec![MockResponse::ok(Vec::new())
            .header("MS-ASProtocolVersions", "12.0, 14.0,14.1")
            .header("MS-ASProtocolCommands", "Sync, FolderSync, ItemOperations")]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let options = transport.options().expect("options ok");
        assert_eq!(options.status, 200);
        assert_eq!(options.protocol_versions, vec!["12.0", "14.0", "14.1"]);
        assert_eq!(
            options.commands,
            vec!["Sync", "FolderSync", "ItemOperations"]
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "OPTIONS");
        assert_eq!(request.target, "/Microsoft-Server-ActiveSync");
        assert!(request.header("Authorization").is_none());
        assert!(request.body.is_empty());
    }

    #[test]
    fn options_retries_on_5xx_and_maps_401_to_auth() {
        let server = MockServer::start(vec![
            MockResponse::status(503, "busy"),
            MockResponse::ok(Vec::new()).header("MS-ASProtocolVersions", "12.0"),
            MockResponse::status(401, "unauthorized"),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let options = transport.options().expect("options retry ok");
        assert_eq!(options.protocol_versions, vec!["12.0"]);
        assert_eq!(server.request_count(), 2);

        let err = transport.options().unwrap_err();
        assert!(matches!(err, Error::Auth(_)));
        assert_eq!(server.request_count(), 3);
    }

    #[test]
    fn debug_output_redacts_password_and_error_does_not_contain_auth() {
        let server = MockServer::start(vec![MockResponse::status(401, "nope")]);
        let config = TransportConfig::new(
            server.host(),
            TEST_EMAIL,
            TEST_PASSWORD,
            TEST_DEVICE_ID,
            TEST_DEVICE_TYPE,
        )
        .with_scheme(Scheme::Http);
        let config_debug = format!("{config:?}");
        assert!(!config_debug.contains(TEST_PASSWORD));
        assert!(config_debug.contains("<redacted>"));

        let transport = Transport::new(config);
        let transport_debug = format!("{transport:?}");
        assert!(!transport_debug.contains(TEST_PASSWORD));
        assert!(!transport_debug.contains(&expected_auth()));
        assert!(transport_debug.contains("<redacted>"));

        // base_url 不含密码/授权头。
        assert!(!transport.base_url().contains(TEST_PASSWORD));
        assert_eq!(
            transport.base_url(),
            format!("http://{}/Microsoft-Server-ActiveSync", server.host())
        );

        let err = transport.post("FolderSync", b"x", false).unwrap_err();
        assert!(!err.to_string().contains(TEST_PASSWORD));
        assert!(!format!("{err:?}").contains(TEST_PASSWORD));
        assert!(!err.to_string().contains(&expected_auth()));
    }

    #[test]
    fn retry_delay_is_exponential_and_saturating() {
        let base = Duration::from_millis(100);
        assert_eq!(retry_delay(base, 0), Duration::from_millis(100));
        assert_eq!(retry_delay(base, 1), Duration::from_millis(200));
        assert_eq!(retry_delay(base, 2), Duration::from_millis(400));
        assert_eq!(retry_delay(Duration::ZERO, 3), Duration::ZERO);
        // 极端指数不 panic。
        let _ = retry_delay(base, 64);
    }

    #[test]
    fn sanitize_text_redacts_and_truncates() {
        let cleaned = sanitize_text("a\nsecret\x00b", &["secret"], 100);
        assert_eq!(cleaned, "a *** b");
        assert!(!cleaned.contains('\n'));
        let long = "x".repeat(300);
        let truncated = sanitize_text(&long, &[], 10);
        assert_eq!(truncated, "xxxxxxxxxx...");
        assert_eq!(sanitize_text("  \n\t ", &[], 10), "");
    }

    #[test]
    fn map_http_status_variants() {
        assert!(matches!(map_http_status(401, ""), Error::Auth(_)));
        assert!(matches!(map_http_status(403, "denied"), Error::Auth(_)));
        assert!(matches!(map_http_status(400, "bad"), Error::Protocol(_)));
        assert!(matches!(map_http_status(500, "err"), Error::Protocol(_)));
    }

    #[test]
    fn http_redirect_is_not_followed_and_maps_to_protocol() {
        let auth = expected_auth();
        let token = auth
            .strip_prefix("Basic ")
            .expect("basic auth prefix")
            .to_string();
        let location =
            format!("/evil?password={TEST_PASSWORD}&token={token}&Authorization=Basic%20{token}");
        let server = MockServer::start(vec![
            MockResponse::status(302, "moved").header("Location", &location),
            MockResponse::ok(b"SHOULD NOT BE REQUESTED".to_vec()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.post("FolderSync", b"x", true).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("302"));
        assert!(message.contains("Location"));
        assert!(message.contains("/evil"));
        assert!(message.contains("moved"));
        assert!(message.contains("***"));
        assert!(!message.contains(TEST_PASSWORD));
        assert!(!message.contains(&token));
        assert!(!message.contains(&token[..16]));
        assert!(!message.contains("Basic "));

        let requests = server.requests();
        assert_eq!(requests.len(), 1, "3xx must not be followed");
        assert_eq!(requests[0].method, "POST");
        assert!(requests[0].target.contains("Cmd=FolderSync"));
        assert!(!requests[0].target.contains("/evil"));
    }

    #[test]
    fn options_redirect_is_not_followed_and_maps_to_protocol() {
        let server = MockServer::start(vec![
            MockResponse::status(301, "").header("Location", "http://127.0.0.1/elsewhere"),
            MockResponse::ok(Vec::new()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        let err = transport.options().unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("301"));
        assert!(message.contains("/elsewhere"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "OPTIONS");
    }

    #[test]
    fn error_snippet_redacts_before_truncating_across_old_boundary() {
        let auth = expected_auth();
        let token = auth
            .strip_prefix("Basic ")
            .expect("basic auth prefix")
            .to_string();

        // 旧实现先读前 256 字节再脱敏：以下三种敏感串都从边界前开始、跨越 256。
        let mut password_body = "x".repeat(246);
        password_body.push_str(TEST_PASSWORD);
        password_body.push_str(" tail");

        let mut basic_body = "y".repeat(250);
        basic_body.push_str(&auth);
        basic_body.push_str(" tail");

        let mut bare_token_body = "z".repeat(230);
        bare_token_body.push_str(&token);
        bare_token_body.push_str(" tail");

        let server = MockServer::start(vec![
            MockResponse::status(400, password_body),
            MockResponse::status(400, basic_body),
            MockResponse::status(400, bare_token_body),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 3);

        for _ in 0..3 {
            let err = transport.post("FolderSync", b"x", true).unwrap_err();
            assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
            let message = err.to_string();
            assert!(
                !message.contains(TEST_PASSWORD),
                "leaked password: {message}"
            );
            assert!(
                !message.contains(&TEST_PASSWORD[..8]),
                "leaked password fragment"
            );
            assert!(!message.contains(&token), "leaked base64 token: {message}");
            assert!(!message.contains(&token[..16]), "leaked token fragment");
            assert!(!message.contains("Basic "), "leaked Basic prefix");
            assert!(!message.contains("Authorization"), "leaked Authorization");
            assert!(message.contains("***"));
        }
    }

    #[test]
    fn map_redirect_status_contains_status_and_location() {
        let err = map_redirect_status(302, Some("https://example.com/next"), "");
        assert!(matches!(err, Error::Protocol(_)));
        let message = err.to_string();
        assert!(message.contains("302"));
        assert!(message.contains("https://example.com/next"));

        let err = map_redirect_status(307, None, "body");
        assert!(err.to_string().contains("307"));
        assert!(err.to_string().contains("body"));
    }

    struct StubLimitedTransport {
        body: Vec<u8>,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl CommandTransport for StubLimitedTransport {
        fn post(&self, _cmd: &str, _body: &[u8], _idempotent: bool) -> Result<Vec<u8>> {
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.body.clone())
        }
    }

    fn raw_http_server(
        response: Vec<u8>,
        listen_for: Duration,
    ) -> (
        String,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::thread::JoinHandle<()>,
    ) {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind raw server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let count_for_thread = Arc::clone(&count);
        let handle = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while start.elapsed() < listen_for {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
                        count_for_thread.fetch_add(1, Ordering::Relaxed);
                        let mut request = Vec::new();
                        let mut buf = [0u8; 1024];
                        loop {
                            match stream.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    request.extend_from_slice(&buf[..n]);
                                    if request.windows(4).any(|w| w == b"\r\n\r\n") {
                                        break;
                                    }
                                }
                            }
                        }
                        let _ = stream.write_all(&response);
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        (addr.to_string(), count, handle)
    }

    #[test]
    fn post_limited_default_fallback_checks_length_and_keeps_post_behavior() {
        let stub = StubLimitedTransport {
            body: vec![1, 2, 3, 4],
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        assert_eq!(
            CommandTransport::post_limited(&stub, "ItemOperations", b"x", true, 4).unwrap(),
            vec![1, 2, 3, 4]
        );
        let err = CommandTransport::post_limited(&stub, "ItemOperations", b"x", true, 3)
            .expect_err("over limit");
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert_eq!(stub.calls.load(std::sync::atomic::Ordering::Relaxed), 2);

        // Transport 的实现：普通 post 不受限制，post_limited 上限内成功。
        let body = vec![7u8; 2048];
        let server = MockServer::start(vec![
            MockResponse::ok(body.clone()),
            MockResponse::ok(body.clone()),
        ]);
        let transport = test_transport(&server, Duration::from_secs(2), 1);
        assert_eq!(
            transport.post("ItemOperations", b"req", true).unwrap(),
            body
        );
        assert_eq!(
            transport
                .post_limited("ItemOperations", b"req", true, body.len())
                .unwrap(),
            body
        );
    }

    #[test]
    fn post_limited_content_length_precheck_is_fatal_without_reading_or_retry() {
        use std::io::Write;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(false).unwrap();
        let addr = listener.local_addr().unwrap();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_thread = std::sync::Arc::clone(&count);
        let handle = std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(350) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        count_thread.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let mut request = Vec::new();
                        let mut buf = [0u8; 1024];
                        use std::io::Read;
                        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                            match stream.read(&mut buf) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => request.extend_from_slice(&buf[..n]),
                            }
                        }
                        // 声明超大 Content-Length，但先只发头；若客户端尝试读 body 会等超时。
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 999999\r\nConnection: close\r\n\r\n",
                        );
                        let _ = stream.flush();
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(_) => break,
                }
            }
        });
        let transport = Transport::new(
            TransportConfig::new(
                addr.to_string(),
                TEST_EMAIL,
                TEST_PASSWORD,
                TEST_DEVICE_ID,
                TEST_DEVICE_TYPE,
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_secs(2))
            .with_retry(3, Duration::ZERO),
        );
        let started = std::time::Instant::now();
        let err = transport
            .post_limited("ItemOperations", b"req", true, 16)
            .expect_err("precheck must reject");
        let elapsed = started.elapsed();
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(
            !err.to_string().contains("999999"),
            "must not echo header value: {err}"
        );
        assert!(elapsed < Duration::from_millis(250), "elapsed={elapsed:?}");
        let _ = handle.join();
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn post_limited_streaming_over_limit_without_content_length_is_fatal_no_retry() {
        let sentinel = "STREAMING_SENTINEL_BODY";
        let mut response = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        response.extend_from_slice(sentinel.as_bytes());
        response.extend(std::iter::repeat_n(b'x', 8192));
        let (host, count, handle) = raw_http_server(response, Duration::from_millis(300));
        let transport = Transport::new(
            TransportConfig::new(
                host,
                TEST_EMAIL,
                TEST_PASSWORD,
                TEST_DEVICE_ID,
                TEST_DEVICE_TYPE,
            )
            .with_scheme(Scheme::Http)
            .with_timeout(Duration::from_secs(2))
            .with_retry(3, Duration::ZERO),
        );
        let err = transport
            .post_limited("ItemOperations", b"req", true, 1024)
            .expect_err("streaming limit must reject");
        assert!(matches!(err, Error::Protocol(_)), "{err:?}");
        assert!(!err.to_string().contains(sentinel), "{err}");
        let _ = handle.join();
        assert_eq!(count.load(std::sync::atomic::Ordering::Relaxed), 1);
        const { assert!(MAX_MIME_FETCH_RESPONSE_BYTES == 64 * 1024 * 1024) };
    }
}
