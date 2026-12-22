//! `watch` 编排：Ping 长轮询 → 对发生变化的文件夹执行增量 Sync → 输出事件。
//!
//! - 目标文件夹与心跳在联网前解析/校验；本地无账号数据时提示先 `eas-cli sync`。
//! - Ping 请求使用 `idempotent=false`（不自动重试，避免长轮询被传输层重试放大）。
//! - 循环模式只重试 Ping 的 `Error::Network`（指数退避 2s → 30s，成功 Ping 后重置）；
//!   `--once` 及认证/协议/配置错误直接返回。
//! - `Status=2` 只同步同时在监听集合内的 folder server_id；未监听 id 发出 warning 并忽略。
use std::collections::HashSet;
use std::time::Duration;

use serde::Serialize;

use crate::config::AccountConfig;
use crate::eas::ping::{self, PingResponse, MAX_HEARTBEAT, MIN_HEARTBEAT};
use crate::eas::transport::CommandTransport;
use crate::error::{Error, Result};
use crate::service::sync::{self as sync_service, FolderSyncSummary, SyncOptions};
use crate::store::{Store, StoredFolder};

/// Ping 网络错误后的初始重试退避（秒）。
pub const INITIAL_RETRY_BACKOFF_SECS: u64 = 2;
/// Ping 网络错误后的最大重试退避（秒）。
pub const MAX_RETRY_BACKOFF_SECS: u64 = 30;
/// `Status=2` 但没有可同步的已监听文件夹时的短退避（秒），避免异常服务端导致忙循环。
pub const EMPTY_CHANGES_BACKOFF_SECS: u64 = 1;
/// Ping 请求的文件夹 class。
const PING_FOLDER_CLASS: &str = "Email";

/// `watch` 运行参数（来自 CLI）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchOptions {
    /// `-f/--folder` 列表（显示名或 server_id）；为空且未 `--all` 时默认收件箱。
    pub folders: Vec<String>,
    /// `--all`：监听所有邮件类型文件夹。
    pub all: bool,
    /// 心跳秒数（合法范围 60..=8000）。
    pub heartbeat: u32,
    /// `--once`：只执行一轮 Ping（有变化则同步后）并退出。
    pub once: bool,
    /// 最多执行的 Ping 轮数；生产为 `None`（不限），单测用于限制循环轮数。
    pub max_rounds: Option<u64>,
}

/// 被监听的文件夹（用于启动事件/NDJSON 输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WatchFolder {
    pub server_id: String,
    pub name: String,
}

/// `watch` 向上层输出的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// 启动完成（目标文件夹已解析、Ping 尚未发出）。
    Started {
        heartbeat: u32,
        folders: Vec<WatchFolder>,
    },
    /// 某个变化的文件夹增量同步完成。
    Sync {
        folder_server_id: String,
        summary: FolderSyncSummary,
    },
    /// `--once` 模式下本轮无变化。
    NoChanges,
}

/// 上层输出回调：事件（stdout / NDJSON）、进度（stderr）、警告（stderr）。
pub trait WatchReporter {
    fn event(&mut self, event: &WatchEvent) -> Result<()>;
    fn progress(&mut self, message: &str);
    fn warning(&mut self, message: &str);
}

/// 单行 JSON（NDJSON）事件序列化；字段名/顺序符合 `watch --json` 契约。
pub fn event_json_line(event: &WatchEvent) -> Result<String> {
    #[derive(Serialize)]
    struct StartedEvent<'a> {
        event: &'static str,
        heartbeat: u32,
        folders: &'a [WatchFolder],
    }
    #[derive(Serialize)]
    struct SyncEvent<'a> {
        event: &'static str,
        folder_server_id: &'a str,
        summary: &'a FolderSyncSummary,
    }
    #[derive(Serialize)]
    struct NoChangesEvent {
        event: &'static str,
    }
    let serialized = match event {
        WatchEvent::Started { heartbeat, folders } => serde_json::to_string(&StartedEvent {
            event: "started",
            heartbeat: *heartbeat,
            folders,
        }),
        WatchEvent::Sync {
            folder_server_id,
            summary,
        } => serde_json::to_string(&SyncEvent {
            event: "sync",
            folder_server_id,
            summary,
        }),
        WatchEvent::NoChanges => serde_json::to_string(&NoChangesEvent {
            event: "no_changes",
        }),
    };
    serialized.map_err(|err| Error::Config(format!("failed to serialize JSON output: {err}")))
}

/// 人类可读启动信息（写 stderr）。
pub fn format_started_human(heartbeat: u32, folders: &[WatchFolder]) -> String {
    let list = folders
        .iter()
        .map(|folder| format!("{} ({})", folder.name, folder.server_id))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "watching {} folder(s): {}; heartbeat={}s",
        folders.len(),
        list,
        heartbeat
    )
}

/// 人类可读单文件夹同步摘要（写 stdout）。
pub fn format_sync_human(summary: &FolderSyncSummary) -> String {
    let key = summary.final_sync_key.as_deref().unwrap_or("-");
    let mut line = format!(
        "{} ({}): adds={} updates={} deletes={} pages={} sync_key={}",
        summary.folder,
        summary.server_id,
        summary.adds,
        summary.updates,
        summary.deletes,
        summary.pages,
        key
    );
    if summary.rebootstrapped {
        line.push_str(" (re-bootstrapped)");
    }
    if summary.hit_max_pages {
        line.push_str(" (hit max_pages)");
    }
    line
}

/// 下一次 Ping 网络错误退避：翻倍并封顶 30 秒。
pub fn next_backoff(current: Duration) -> Duration {
    let capped = Duration::from_secs(MAX_RETRY_BACKOFF_SECS);
    let doubled = current.saturating_mul(2);
    if doubled > capped {
        capped
    } else {
        doubled
    }
}

/// `watch` 执行器；分离 ping/sync 传输以便测试与独立超时配置。
pub struct WatchRunner<'a> {
    pub store: &'a Store,
    pub ping_transport: &'a dyn CommandTransport,
    pub sync_transport: &'a dyn CommandTransport,
    pub account: &'a AccountConfig,
    pub options: &'a WatchOptions,
    pub base_sync: &'a SyncOptions,
    /// 可选：调用方预先解析好的监听目标（main 在读取 Keychain 前预解析目标并传回，
    /// 避免重复解析）；为 `None` 时按 `options` 在内部解析。
    pub resolved_targets: Option<&'a [StoredFolder]>,
}

impl WatchRunner<'_> {
    /// 生产入口：真实等待重试退避。
    pub fn run(&self, reporter: &mut dyn WatchReporter) -> Result<()> {
        let mut sleep = |duration: Duration| std::thread::sleep(duration);
        self.run_with_sleep(reporter, &mut sleep)
    }

    /// 可注入等待函数的入口（单测用于记录/跳过退避等待）。
    pub fn run_with_sleep(
        &self,
        reporter: &mut dyn WatchReporter,
        sleep: &mut dyn FnMut(Duration),
    ) -> Result<()> {
        ping::validate_heartbeat(self.options.heartbeat)?;
        if self.options.all && !self.options.folders.is_empty() {
            return Err(Error::InvalidInput(
                "--all cannot be combined with -f/--folder".to_string(),
            ));
        }
        let targets: Vec<StoredFolder> = match self.resolved_targets {
            Some(targets) => targets.to_vec(),
            None => resolve_watch_targets(
                self.store,
                self.account,
                &self.options.folders,
                self.options.all,
            )?,
        };
        let folders_for_request: Vec<(&str, &str)> = targets
            .iter()
            .map(|folder| (folder.server_id.as_str(), PING_FOLDER_CLASS))
            .collect();
        let request = ping::build_request(self.options.heartbeat, &folders_for_request)?;
        let watched_folders: Vec<WatchFolder> = targets
            .iter()
            .map(|folder| WatchFolder {
                server_id: folder.server_id.clone(),
                name: folder.name.clone(),
            })
            .collect();
        reporter.event(&WatchEvent::Started {
            heartbeat: self.options.heartbeat,
            folders: watched_folders,
        })?;
        let monitored: HashSet<&str> = targets
            .iter()
            .map(|folder| folder.server_id.as_str())
            .collect();
        let initial_backoff = Duration::from_secs(INITIAL_RETRY_BACKOFF_SECS);
        let mut backoff = initial_backoff;
        let mut warned_unwatched: HashSet<String> = HashSet::new();
        let mut rounds: u64 = 0;
        loop {
            if self
                .options
                .max_rounds
                .is_some_and(|max_rounds| rounds >= max_rounds)
            {
                return Ok(());
            }
            rounds += 1;
            let bytes = match self.ping_transport.post("Ping", &request, false) {
                Ok(bytes) => bytes,
                Err(err) => {
                    if self.options.once || !matches!(err, Error::Network(_)) {
                        return Err(err);
                    }
                    reporter.warning(&format!(
                        "Ping failed ({}); retrying in {}s",
                        err,
                        backoff.as_secs()
                    ));
                    sleep(backoff);
                    backoff = next_backoff(backoff);
                    continue;
                }
            };
            let response = ping::parse_response(&bytes)?;
            backoff = initial_backoff;
            match response {
                PingResponse::NoChanges => {
                    if self.options.once {
                        reporter.event(&WatchEvent::NoChanges)?;
                        return Ok(());
                    }
                }
                PingResponse::Changes(ids) => {
                    let synced =
                        self.sync_changed(reporter, &monitored, &mut warned_unwatched, &ids)?;
                    if synced == 0 {
                        // 没有任何已监听 folder 实际同步：--once 视为无变化；
                        // 循环模式短退避，避免异常服务端持续 Status=2 导致忙循环。
                        if self.options.once {
                            reporter.event(&WatchEvent::NoChanges)?;
                            return Ok(());
                        }
                        sleep(Duration::from_secs(EMPTY_CHANGES_BACKOFF_SECS));
                    } else if self.options.once {
                        return Ok(());
                    }
                }
                PingResponse::HeartbeatInvalid { server_heartbeat } => {
                    return Err(heartbeat_invalid_error(server_heartbeat));
                }
            }
        }
    }

    /// 返回实际同步的文件夹数（事件数）；未监听的 id 只 warning 并忽略。
    fn sync_changed(
        &self,
        reporter: &mut dyn WatchReporter,
        monitored: &HashSet<&str>,
        warned_unwatched: &mut HashSet<String>,
        ids: &[String],
    ) -> Result<usize> {
        let mut seen = HashSet::new();
        let mut synced = 0usize;
        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            if !monitored.contains(id.as_str()) {
                // 同一未监听 id 在整个 watch 周期内只警告一次，避免异常服务端刷屏。
                if warned_unwatched.insert(id.clone()) {
                    reporter.warning(&format!(
                        "ignoring Ping change for unwatched folder server_id {id}"
                    ));
                }
                continue;
            }
            let mut options = self.base_sync.clone();
            options.folder = Some(id.clone());
            options.all = false;
            let outcome = sync_service::sync_folders_with_progress(
                self.store,
                self.sync_transport,
                self.account,
                &options,
                &mut |message| reporter.progress(message),
            )?;
            for summary in outcome.folders {
                synced += 1;
                reporter.event(&WatchEvent::Sync {
                    folder_server_id: id.clone(),
                    summary,
                })?;
            }
        }
        Ok(synced)
    }
}

/// 在联网/读取凭据前解析并校验监听目标（默认收件箱 / `-f` / `--all`）。
///
/// 需要本地已同步账号及文件夹数据；缺失时返回含 `eas-cli sync` 指引的 [`Error::Config`]。
pub fn resolve_watch_targets(
    store: &Store,
    account: &AccountConfig,
    queries: &[String],
    all: bool,
) -> Result<Vec<StoredFolder>> {
    let local = store.account_by_email(&account.email)?.ok_or_else(|| {
        Error::Config(format!(
            "no local mailbox data for {}; run `eas-cli sync` first",
            account.email
        ))
    })?;
    let local_folders = store.list_folders(local.id)?;
    let candidates: Vec<StoredFolder> = if all {
        let folders: Vec<StoredFolder> = local_folders
            .iter()
            .filter(|folder| sync_service::MAIL_FOLDER_TYPES.contains(&folder.folder_type))
            .cloned()
            .collect();
        if folders.is_empty() {
            return Err(no_mail_folders_error(&account.email));
        }
        folders
    } else if queries.is_empty() {
        if local_folders.is_empty() {
            return Err(no_mail_folders_error(&account.email));
        }
        vec![sync_service::resolve_folder(store, local.id, None)?]
    } else {
        let mut folders = Vec::with_capacity(queries.len());
        for query in queries {
            folders.push(sync_service::resolve_folder(store, local.id, Some(query))?);
        }
        folders
    };
    // 按 server_id 去重并保持首次出现顺序。
    let mut seen = HashSet::new();
    let mut targets = Vec::with_capacity(candidates.len());
    for folder in candidates {
        if seen.insert(folder.server_id.clone()) {
            targets.push(folder);
        }
    }
    Ok(targets)
}

fn no_mail_folders_error(email: &str) -> Error {
    Error::Config(format!(
        "no mail folders found for {email}; run `eas-cli sync` first"
    ))
}
fn heartbeat_invalid_error(server_heartbeat: Option<u32>) -> Error {
    let mut message = format!(
        "Ping failed: heartbeat invalid (Status=5); valid heartbeat range is {MIN_HEARTBEAT}..={MAX_HEARTBEAT}"
    );
    if let Some(hint) = server_heartbeat {
        message.push_str(&format!("; server suggests HeartbeatInterval={hint}"));
    }
    Error::Protocol(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eas::models::Folder;
    use crate::eas::sync::DEFAULT_TRUNCATION_SIZE;
    use crate::wbxml::{self, encode, tokens, WbxmlNode};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_PING: u8 = tokens::PAGE_PING;
    const PAGE_FH: u8 = tokens::PAGE_FOLDER_HIERARCHY;
    const PAGE_AS: u8 = tokens::PAGE_AIRSYNC;
    const PAGE_EMAIL: u8 = tokens::PAGE_EMAIL;

    enum MockReply {
        Ok(Vec<u8>),
        Err(Error),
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
                Some(MockReply::Err(err)) => Err(err),
                None => Err(Error::Network(format!(
                    "mock transport exhausted before {cmd}"
                ))),
            }
        }
    }

    #[derive(Debug, Default)]
    struct Recorder {
        events: Vec<WatchEvent>,
        progress: Vec<String>,
        warnings: Vec<String>,
    }

    impl WatchReporter for Recorder {
        fn event(&mut self, event: &WatchEvent) -> Result<()> {
            self.events.push(event.clone());
            Ok(())
        }

        fn progress(&mut self, message: &str) {
            self.progress.push(message.to_string());
        }

        fn warning(&mut self, message: &str) {
            self.warnings.push(message.to_string());
        }
    }

    fn ok(bytes: Vec<u8>) -> MockReply {
        MockReply::Ok(bytes)
    }

    fn net_err(message: &str) -> MockReply {
        MockReply::Err(Error::Network(message.to_string()))
    }

    fn test_account() -> AccountConfig {
        AccountConfig {
            email: "alice@example.com".to_string(),
            server: "mail.example.com".to_string(),
            device_id: "eascli-12345678".to_string(),
            device_type: "eascli".to_string(),
        }
    }

    fn base_sync_options() -> SyncOptions {
        SyncOptions {
            folder: None,
            all: false,
            filter_type: 6,
            window_size: 25,
            max_pages: 40,
            truncation_size: DEFAULT_TRUNCATION_SIZE,
        }
    }

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TempDb {
        fn new(name: &str) -> Self {
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "eas-cli-service-watch-test-{}-{}-{}",
                std::process::id(),
                id,
                name
            ));
            let _ = fs::remove_dir_all(&dir);
            let path = dir.join("eas.db");
            Self { dir, path }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn seed_account(store: &Store) -> i64 {
        store
            .upsert_account(
                "alice@example.com",
                "mail.example.com",
                "eascli-12345678",
                "eascli",
            )
            .unwrap()
    }

    fn seed_folders(store: &Store, folders: &[(&str, &str, u8)], keys: &[(&str, &str)]) -> i64 {
        let account_id = seed_account(store);
        let models: Vec<Folder> = folders
            .iter()
            .map(|(server_id, name, folder_type)| Folder {
                server_id: (*server_id).to_string(),
                parent_id: "0".to_string(),
                display_name: (*name).to_string(),
                folder_type: *folder_type,
            })
            .collect();
        store.upsert_folders(account_id, &models).unwrap();
        for (server_id, key) in keys {
            let folder = store
                .folder_by_server_id(account_id, server_id)
                .unwrap()
                .expect("seeded folder");
            store.save_sync_key(folder.id, key).unwrap();
        }
        account_id
    }

    fn ping_status(status: &str) -> Vec<u8> {
        encode(&WbxmlNode::with_children(
            PAGE_PING,
            "Ping",
            vec![WbxmlNode::text(PAGE_PING, "Status", status)],
        ))
        .expect("encode Ping")
    }

    fn ping_changes(ids: &[&str]) -> Vec<u8> {
        let folders: Vec<WbxmlNode> = ids
            .iter()
            .map(|id| WbxmlNode::text(PAGE_PING, "Folder", *id))
            .collect();
        encode(&WbxmlNode::with_children(
            PAGE_PING,
            "Ping",
            vec![
                WbxmlNode::text(PAGE_PING, "Status", "2"),
                WbxmlNode::with_children(PAGE_PING, "Folders", folders),
            ],
        ))
        .expect("encode Ping changes")
    }

    fn ping_invalid_heartbeat(server_heartbeat: Option<&str>) -> Vec<u8> {
        let mut children = vec![WbxmlNode::text(PAGE_PING, "Status", "5")];
        if let Some(hb) = server_heartbeat {
            children.push(WbxmlNode::text(PAGE_PING, "HeartbeatInterval", hb));
        }
        encode(&WbxmlNode::with_children(PAGE_PING, "Ping", children))
            .expect("encode Ping invalid heartbeat")
    }

    fn foldersync_response(folders: &[(&str, &str, u8)]) -> Vec<u8> {
        let adds: Vec<WbxmlNode> = folders
            .iter()
            .map(|(server_id, name, folder_type)| {
                WbxmlNode::with_children(
                    PAGE_FH,
                    "Add",
                    vec![
                        WbxmlNode::text(PAGE_FH, "ServerId", *server_id),
                        WbxmlNode::text(PAGE_FH, "ParentId", "0"),
                        WbxmlNode::text(PAGE_FH, "DisplayName", *name),
                        WbxmlNode::text(PAGE_FH, "Type", folder_type.to_string()),
                    ],
                )
            })
            .collect();
        let mut children = vec![
            WbxmlNode::text(PAGE_FH, "Status", "1"),
            WbxmlNode::text(PAGE_FH, "SyncKey", "1"),
        ];
        if !adds.is_empty() {
            children.push(WbxmlNode::with_children(PAGE_FH, "Changes", adds));
        }
        encode(&WbxmlNode::with_children(PAGE_FH, "FolderSync", children)).expect("encode")
    }

    fn add_node(server_id: &str, subject: &str) -> WbxmlNode {
        WbxmlNode::with_children(
            PAGE_AS,
            "Add",
            vec![
                WbxmlNode::text(PAGE_AS, "ServerId", server_id),
                WbxmlNode::with_children(
                    PAGE_AS,
                    "ApplicationData",
                    vec![WbxmlNode::text(PAGE_EMAIL, "Subject", subject)],
                ),
            ],
        )
    }

    fn sync_response(collection_id: &str, sync_key: &str, adds: Vec<WbxmlNode>) -> Vec<u8> {
        let mut collection_children = vec![
            WbxmlNode::text(PAGE_AS, "SyncKey", sync_key),
            WbxmlNode::text(PAGE_AS, "CollectionId", collection_id),
            WbxmlNode::text(PAGE_AS, "Status", "1"),
        ];
        if !adds.is_empty() {
            collection_children.push(WbxmlNode::with_children(PAGE_AS, "Commands", adds));
        }
        let root = WbxmlNode::with_children(
            PAGE_AS,
            "Sync",
            vec![WbxmlNode::with_children(
                PAGE_AS,
                "Collections",
                vec![WbxmlNode::with_children(
                    PAGE_AS,
                    "Collection",
                    collection_children,
                )],
            )],
        );
        encode(&root).expect("encode Sync response")
    }

    fn request_sync_key(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Sync request");
        let root = &nodes[0];
        let collection = root
            .child_named(PAGE_AS, "Collections")
            .and_then(|node| node.child_named(PAGE_AS, "Collection"))
            .expect("Collection in Sync request");
        collection
            .child_named(PAGE_AS, "SyncKey")
            .and_then(WbxmlNode::text_value)
            .expect("SyncKey in Sync request")
            .to_string()
    }

    fn request_collection_id(body: &[u8]) -> String {
        let nodes = wbxml::decode(body).expect("decode Sync request");
        let root = &nodes[0];
        let collection = root
            .child_named(PAGE_AS, "Collections")
            .and_then(|node| node.child_named(PAGE_AS, "Collection"))
            .expect("Collection in Sync request");
        collection
            .child_named(PAGE_AS, "CollectionId")
            .and_then(WbxmlNode::text_value)
            .expect("CollectionId in Sync request")
            .to_string()
    }

    fn request_ping_info(body: &[u8]) -> (String, Vec<(String, String)>) {
        let nodes = wbxml::decode(body).expect("decode Ping request");
        let root = &nodes[0];
        assert_eq!(root.page, PAGE_PING);
        assert_eq!(root.name, Some("Ping"));
        let heartbeat = root
            .child_named(PAGE_PING, "HeartbeatInterval")
            .and_then(WbxmlNode::text_value)
            .expect("HeartbeatInterval")
            .to_string();
        let folders = root
            .child_named(PAGE_PING, "Folders")
            .expect("Folders")
            .children
            .iter()
            .map(|folder| {
                let id = folder
                    .child_named(PAGE_PING, "Id")
                    .and_then(WbxmlNode::text_value)
                    .expect("Id")
                    .to_string();
                let class = folder
                    .child_named(PAGE_PING, "Class")
                    .and_then(WbxmlNode::text_value)
                    .expect("Class")
                    .to_string();
                (id, class)
            })
            .collect();
        (heartbeat, folders)
    }

    fn run_runner(
        store: &Store,
        ping: &MockTransport,
        sync: &MockTransport,
        options: &WatchOptions,
    ) -> Result<Recorder> {
        let account = test_account();
        let base_sync = base_sync_options();
        let runner = WatchRunner {
            store,
            ping_transport: ping,
            sync_transport: sync,
            account: &account,
            options,
            base_sync: &base_sync,
            resolved_targets: None,
        };
        let mut recorder = Recorder::default();
        runner.run(&mut recorder)?;
        Ok(recorder)
    }

    fn options(folders: &[&str], all: bool, once: bool) -> WatchOptions {
        WatchOptions {
            folders: folders.iter().map(|value| (*value).to_string()).collect(),
            all,
            heartbeat: 60,
            once,
            max_rounds: None,
        }
    }

    fn run_runner_recording_sleep(
        store: &Store,
        ping: &MockTransport,
        sync: &MockTransport,
        options: &WatchOptions,
    ) -> (Result<Recorder>, Vec<Duration>) {
        let account = test_account();
        let base_sync = base_sync_options();
        let runner = WatchRunner {
            store,
            ping_transport: ping,
            sync_transport: sync,
            account: &account,
            options,
            base_sync: &base_sync,
            resolved_targets: None,
        };
        let mut recorder = Recorder::default();
        let mut sleeps: Vec<Duration> = Vec::new();
        let result = runner
            .run_with_sleep(&mut recorder, &mut |duration| sleeps.push(duration))
            .map(|()| recorder);
        (result, sleeps)
    }

    #[test]
    fn status_1_once_reports_no_changes_without_sync() {
        let db = TempDb::new("once-no-changes");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![ok(ping_status("1"))]);
        let sync = MockTransport::new(vec![]);
        let recorder = run_runner(&store, &ping, &sync, &options(&[], false, true)).expect("run");
        assert_eq!(
            recorder.events,
            vec![
                WatchEvent::Started {
                    heartbeat: 60,
                    folders: vec![WatchFolder {
                        server_id: "1".to_string(),
                        name: "收件箱".to_string(),
                    }],
                },
                WatchEvent::NoChanges,
            ]
        );
        assert!(sync.requests().is_empty(), "Status=1 must not sync");
        let ping_requests = ping.requests();
        assert_eq!(ping_requests.len(), 1);
        assert_eq!(ping_requests[0].0, "Ping");
        assert!(!ping_requests[0].2, "Ping must be non-idempotent");
        let (heartbeat, folders) = request_ping_info(&ping_requests[0].1);
        assert_eq!(heartbeat, "60");
        assert_eq!(folders, vec![("1".to_string(), "Email".to_string())]);
    }

    #[test]
    fn status_1_loop_continues_without_events() {
        let db = TempDb::new("loop-no-changes");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![ok(ping_status("1")), ok(ping_status("1"))]);
        let sync = MockTransport::new(vec![]);
        let mut opts = options(&[], false, false);
        opts.max_rounds = Some(2);
        let recorder = run_runner(&store, &ping, &sync, &opts).expect("run");
        assert_eq!(recorder.events.len(), 1, "only Started in loop mode");
        assert!(matches!(recorder.events[0], WatchEvent::Started { .. }));
        assert_eq!(ping.requests().len(), 2);
        assert!(sync.requests().is_empty());
    }

    #[test]
    fn status_2_syncs_only_watched_folder_and_warns_unwatched() {
        let db = TempDb::new("changes-watched");
        let store = Store::open(&db.path).unwrap();
        seed_folders(
            &store,
            &[("1", "收件箱", 2), ("3", "已发送", 5)],
            &[("1", "10")],
        );
        let ping = MockTransport::new(vec![ok(ping_changes(&["1", "999", "999"]))]);
        let sync = MockTransport::new(vec![
            ok(foldersync_response(&[
                ("1", "收件箱", 2),
                ("3", "已发送", 5),
            ])),
            ok(sync_response("1", "11", vec![add_node("1:a", "hello")])),
        ]);
        let recorder = run_runner(&store, &ping, &sync, &options(&["1"], false, true))
            .expect("run once with changes");
        // 999 不在监听集合：warning 并忽略；"1" 触发增量 Sync。
        assert_eq!(recorder.warnings.len(), 1, "{:?}", recorder.warnings);
        assert!(recorder.warnings[0].contains("999"));
        let sync_requests = sync.requests();
        let commands: Vec<&str> = sync_requests
            .iter()
            .map(|(cmd, _, _)| cmd.as_str())
            .collect();
        assert_eq!(commands, vec!["FolderSync", "Sync"]);
        let sync_body = &sync_requests[1].1;
        assert_eq!(request_collection_id(sync_body), "1");
        assert_eq!(request_sync_key(sync_body), "10");
        assert!(sync_requests[1].2, "Sync stays idempotent");
        let synced = recorder
            .events
            .iter()
            .find_map(|event| match event {
                WatchEvent::Sync {
                    folder_server_id,
                    summary,
                } => Some((folder_server_id.clone(), summary.clone())),
                _ => None,
            })
            .expect("sync event");
        assert_eq!(synced.0, "1");
        assert_eq!(synced.1.server_id, "1");
        assert_eq!(synced.1.adds, 1);
        assert_eq!(synced.1.final_sync_key.as_deref(), Some("11"));
        assert!(!recorder.events.contains(&WatchEvent::NoChanges));
    }

    #[test]
    fn status_2_unwatched_only_is_ignored_without_sync() {
        let db = TempDb::new("changes-unwatched");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![ok(ping_changes(&["999"]))]);
        let sync = MockTransport::new(vec![]);
        let recorder = run_runner(&store, &ping, &sync, &options(&[], false, true)).expect("run");
        // once 模式下没有任何已监听 folder 被同步：按无变化处理。
        assert_eq!(
            recorder.events,
            vec![
                WatchEvent::Started {
                    heartbeat: 60,
                    folders: vec![WatchFolder {
                        server_id: "1".to_string(),
                        name: "收件箱".to_string(),
                    }],
                },
                WatchEvent::NoChanges,
            ]
        );
        assert_eq!(recorder.warnings.len(), 1);
        assert!(recorder.warnings[0].contains("999"));
        assert!(sync.requests().is_empty());
    }

    #[test]
    fn status_2_empty_folders_once_reports_no_changes() {
        let db = TempDb::new("changes-empty-once");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![ok(ping_changes(&[]))]);
        let sync = MockTransport::new(vec![]);
        let (result, sleeps) =
            run_runner_recording_sleep(&store, &ping, &sync, &options(&[], false, true));
        let recorder = result.expect("run once");
        assert_eq!(
            recorder.events,
            vec![
                WatchEvent::Started {
                    heartbeat: 60,
                    folders: vec![WatchFolder {
                        server_id: "1".to_string(),
                        name: "收件箱".to_string(),
                    }],
                },
                WatchEvent::NoChanges,
            ]
        );
        assert!(sleeps.is_empty());
        assert!(recorder.warnings.is_empty());
        assert!(sync.requests().is_empty());
        assert_eq!(ping.requests().len(), 1);
    }

    #[test]
    fn status_2_empty_folders_loop_sleeps_instead_of_busy_looping() {
        let db = TempDb::new("changes-empty-loop");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![ok(ping_changes(&[])), ok(ping_changes(&[]))]);
        let sync = MockTransport::new(vec![]);
        let mut opts = options(&[], false, false);
        opts.max_rounds = Some(2);
        let (result, sleeps) = run_runner_recording_sleep(&store, &ping, &sync, &opts);
        let recorder = result.expect("run loop");
        assert_eq!(
            sleeps,
            vec![
                Duration::from_secs(EMPTY_CHANGES_BACKOFF_SECS),
                Duration::from_secs(EMPTY_CHANGES_BACKOFF_SECS),
            ]
        );
        assert_eq!(EMPTY_CHANGES_BACKOFF_SECS, 1);
        assert_eq!(recorder.events.len(), 1);
        assert!(matches!(recorder.events[0], WatchEvent::Started { .. }));
        assert!(recorder.warnings.is_empty());
        assert!(sync.requests().is_empty());
        assert_eq!(ping.requests().len(), 2);
    }

    #[test]
    fn status_2_unwatched_only_loop_backs_off_and_warns_once() {
        let db = TempDb::new("changes-unwatched-loop");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![ok(ping_changes(&["999"])), ok(ping_changes(&["999"]))]);
        let sync = MockTransport::new(vec![]);
        let mut opts = options(&[], false, false);
        opts.max_rounds = Some(2);
        let (result, sleeps) = run_runner_recording_sleep(&store, &ping, &sync, &opts);
        let recorder = result.expect("run loop");
        assert_eq!(
            sleeps,
            vec![
                Duration::from_secs(EMPTY_CHANGES_BACKOFF_SECS),
                Duration::from_secs(EMPTY_CHANGES_BACKOFF_SECS),
            ]
        );
        // 同一未监听 id 不刷屏：两轮只有一条 warning。
        assert_eq!(recorder.warnings.len(), 1, "{:?}", recorder.warnings);
        assert!(recorder.warnings[0].contains("999"));
        assert_eq!(recorder.events.len(), 1);
        assert!(matches!(recorder.events[0], WatchEvent::Started { .. }));
        assert!(sync.requests().is_empty());
        assert_eq!(ping.requests().len(), 2);
    }

    #[test]
    fn status_2_multiple_watched_folders_sync_each_and_emit_events() {
        let db = TempDb::new("multi-changes");
        let store = Store::open(&db.path).unwrap();
        let account_id = seed_folders(
            &store,
            &[("1", "收件箱", 2), ("3", "已发送", 5)],
            &[("1", "10"), ("3", "20")],
        );
        let ping = MockTransport::new(vec![ok(ping_changes(&["3", "1"]))]);
        let sync = MockTransport::new(vec![
            ok(foldersync_response(&[
                ("1", "收件箱", 2),
                ("3", "已发送", 5),
            ])),
            ok(sync_response("3", "21", vec![add_node("3:a", "sent")])),
            ok(foldersync_response(&[
                ("1", "收件箱", 2),
                ("3", "已发送", 5),
            ])),
            ok(sync_response("1", "11", vec![add_node("1:a", "inbox")])),
        ]);
        let recorder =
            run_runner(&store, &ping, &sync, &options(&["1", "3"], false, true)).expect("run");
        let sync_requests = sync.requests();
        let commands: Vec<&str> = sync_requests
            .iter()
            .map(|(cmd, _, _)| cmd.as_str())
            .collect();
        assert_eq!(commands, vec!["FolderSync", "Sync", "FolderSync", "Sync"]);
        let collections: Vec<String> = sync_requests
            .iter()
            .filter(|(cmd, _, _)| cmd == "Sync")
            .map(|(_, body, _)| request_collection_id(body))
            .collect();
        assert_eq!(collections, vec!["3".to_string(), "1".to_string()]);
        let keys: Vec<String> = sync_requests
            .iter()
            .filter(|(cmd, _, _)| cmd == "Sync")
            .map(|(_, body, _)| request_sync_key(body))
            .collect();
        assert_eq!(keys, vec!["20".to_string(), "10".to_string()]);
        let sync_events: Vec<(String, FolderSyncSummary)> = recorder
            .events
            .iter()
            .filter_map(|event| match event {
                WatchEvent::Sync {
                    folder_server_id,
                    summary,
                } => Some((folder_server_id.clone(), summary.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(sync_events.len(), 2);
        assert_eq!(sync_events[0].0, "3");
        assert_eq!(sync_events[0].1.server_id, "3");
        assert_eq!(sync_events[0].1.adds, 1);
        assert_eq!(sync_events[0].1.final_sync_key.as_deref(), Some("21"));
        assert_eq!(sync_events[1].0, "1");
        assert_eq!(sync_events[1].1.server_id, "1");
        assert_eq!(sync_events[1].1.adds, 1);
        assert_eq!(sync_events[1].1.final_sync_key.as_deref(), Some("11"));
        assert!(!recorder.events.contains(&WatchEvent::NoChanges));
        let folder1 = store.folder_by_server_id(account_id, "1").unwrap().unwrap();
        let folder3 = store.folder_by_server_id(account_id, "3").unwrap().unwrap();
        assert_eq!(
            store.get_sync_key(folder1.id).unwrap().as_deref(),
            Some("11")
        );
        assert_eq!(
            store.get_sync_key(folder3.id).unwrap().as_deref(),
            Some("21")
        );
    }

    #[test]
    fn loop_two_changes_use_new_sync_key_each_round() {
        let db = TempDb::new("loop-two-changes");
        let store = Store::open(&db.path).unwrap();
        let account_id = seed_folders(&store, &[("1", "收件箱", 2)], &[("1", "10")]);
        let folder_id = store
            .folder_by_server_id(account_id, "1")
            .unwrap()
            .unwrap()
            .id;
        let ping = MockTransport::new(vec![ok(ping_changes(&["1"])), ok(ping_changes(&["1"]))]);
        let sync = MockTransport::new(vec![
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response("1", "11", vec![add_node("1:a", "one")])),
            ok(foldersync_response(&[("1", "收件箱", 2)])),
            ok(sync_response("1", "12", vec![add_node("1:b", "two")])),
        ]);
        let mut opts = options(&[], false, false);
        opts.max_rounds = Some(2);
        let recorder = run_runner(&store, &ping, &sync, &opts).expect("run loop");
        let sync_keys: Vec<String> = sync
            .requests()
            .iter()
            .filter(|(cmd, _, _)| cmd == "Sync")
            .map(|(_, body, _)| request_sync_key(body))
            .collect();
        assert_eq!(sync_keys, vec!["10".to_string(), "11".to_string()]);
        assert_eq!(
            store.get_sync_key(folder_id).unwrap().as_deref(),
            Some("12")
        );
        let summaries: Vec<&FolderSyncSummary> = recorder
            .events
            .iter()
            .filter_map(|event| match event {
                WatchEvent::Sync { summary, .. } => Some(summary),
                _ => None,
            })
            .collect();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].final_sync_key.as_deref(), Some("11"));
        assert_eq!(summaries[0].adds, 1);
        assert_eq!(summaries[1].final_sync_key.as_deref(), Some("12"));
        assert_eq!(summaries[1].adds, 1);
        assert_eq!(ping.requests().len(), 2);
    }

    #[test]
    fn status_5_returns_protocol_error_with_range_and_suggestion() {
        let db = TempDb::new("status5");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![ok(ping_invalid_heartbeat(Some("8000")))]);
        let sync = MockTransport::new(vec![]);
        let err = run_runner(&store, &ping, &sync, &options(&[], false, true)).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert_eq!(err.exit_code(), 5);
        let message = err.to_string();
        assert!(message.contains("heartbeat invalid"), "{message}");
        assert!(message.contains("60..=8000"), "{message}");
        assert!(message.contains("8000"), "{message}");
        assert!(sync.requests().is_empty());

        // 无服务端建议值时同样给出合法范围。
        let ping = MockTransport::new(vec![ok(ping_invalid_heartbeat(None))]);
        let sync = MockTransport::new(vec![]);
        let err = run_runner(&store, &ping, &sync, &options(&[], false, true)).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("heartbeat invalid"), "{message}");
        assert!(message.contains("60..=8000"), "{message}");
        assert!(sync.requests().is_empty());
    }

    #[test]
    fn invalid_heartbeat_fails_before_network() {
        for bad in [0u32, 59, 8001] {
            let db = TempDb::new("bad-heartbeat");
            let store = Store::open(&db.path).unwrap();
            seed_folders(&store, &[("1", "收件箱", 2)], &[]);
            let ping = MockTransport::new(vec![]);
            let sync = MockTransport::new(vec![]);
            let mut opts = options(&[], false, true);
            opts.heartbeat = bad;
            let err = run_runner(&store, &ping, &sync, &opts).unwrap_err();
            assert!(matches!(err, Error::Config(_)), "bad={bad}: {err:?}");
            assert!(err.to_string().contains("60..=8000"));
            assert!(ping.requests().is_empty());
            assert!(sync.requests().is_empty());
        }
    }

    #[test]
    fn all_with_empty_mail_folders_fails_before_network() {
        let db = TempDb::new("all-empty");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("9", "Custom", 99)], &[]);
        let ping = MockTransport::new(vec![]);
        let sync = MockTransport::new(vec![]);
        let err = run_runner(&store, &ping, &sync, &options(&[], true, true)).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("no mail folders"), "{err}");
        assert!(ping.requests().is_empty());
        assert!(sync.requests().is_empty());
    }

    #[test]
    fn no_local_account_fails_before_network_and_suggests_sync() {
        let db = TempDb::new("no-account");
        let store = Store::open(&db.path).unwrap();
        let ping = MockTransport::new(vec![]);
        let sync = MockTransport::new(vec![]);
        let err = run_runner(&store, &ping, &sync, &options(&[], false, true)).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("eas-cli sync"), "{err}");
        assert!(ping.requests().is_empty());
        assert!(sync.requests().is_empty());
    }
    #[test]
    fn default_inbox_with_empty_folder_table_suggests_sync() {
        let db = TempDb::new("empty-folders");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[], &[]);
        let ping = MockTransport::new(vec![]);
        let sync = MockTransport::new(vec![]);
        let err = run_runner(&store, &ping, &sync, &options(&[], false, true)).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        let message = err.to_string();
        assert!(message.contains("no mail folders"), "{message}");
        assert!(message.contains("eas-cli sync"), "{message}");
        assert!(ping.requests().is_empty());
        assert!(sync.requests().is_empty());
    }

    #[test]
    fn unknown_folder_fails_before_network() {
        let db = TempDb::new("unknown-folder");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![]);
        let sync = MockTransport::new(vec![]);
        let err = run_runner(&store, &ping, &sync, &options(&["nope"], false, true)).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "got {err:?}");
        assert!(err.to_string().contains("folder not found"), "{err}");
        assert!(ping.requests().is_empty());
        assert!(sync.requests().is_empty());
    }

    #[test]
    fn folder_targets_dedup_and_all_filters_mail_types() {
        let db = TempDb::new("targets");
        let store = Store::open(&db.path).unwrap();
        seed_folders(
            &store,
            &[("1", "收件箱", 2), ("3", "已发送", 5), ("9", "Custom", 99)],
            &[],
        );
        // 重复 -f 目标去重（server_id 与显示名指向同一文件夹）。
        let ping = MockTransport::new(vec![ok(ping_status("1"))]);
        let sync = MockTransport::new(vec![]);
        let recorder = run_runner(
            &store,
            &ping,
            &sync,
            &options(&["1", "收件箱"], false, true),
        )
        .expect("run");
        assert_eq!(
            recorder.events[0],
            WatchEvent::Started {
                heartbeat: 60,
                folders: vec![WatchFolder {
                    server_id: "1".to_string(),
                    name: "收件箱".to_string(),
                }],
            }
        );
        let (_, folders) = request_ping_info(&ping.requests()[0].1);
        assert_eq!(folders, vec![("1".to_string(), "Email".to_string())]);

        // --all 只监听邮件类型文件夹（2,3,4,5,12）。
        let ping = MockTransport::new(vec![ok(ping_status("1"))]);
        let sync = MockTransport::new(vec![]);
        let recorder =
            run_runner(&store, &ping, &sync, &options(&[], true, true)).expect("run all");
        match &recorder.events[0] {
            WatchEvent::Started { folders, .. } => {
                let ids: Vec<&str> = folders.iter().map(|f| f.server_id.as_str()).collect();
                assert_eq!(ids, vec!["1", "3"]);
            }
            other => panic!("unexpected event {other:?}"),
        }
        let (_, folders) = request_ping_info(&ping.requests()[0].1);
        assert_eq!(
            folders,
            vec![
                ("1".to_string(), "Email".to_string()),
                ("3".to_string(), "Email".to_string()),
            ]
        );
    }

    #[test]
    fn ping_network_error_retries_with_exponential_backoff_and_resets() {
        let db = TempDb::new("retry");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        // 两次失败（2s, 4s）→ 成功（重置）→ 再失败（2s）→ 成功。
        let ping = MockTransport::new(vec![
            net_err("boom1"),
            net_err("boom2"),
            ok(ping_status("1")),
            net_err("boom3"),
            ok(ping_status("1")),
        ]);
        let sync = MockTransport::new(vec![]);
        let mut opts = options(&[], false, false);
        opts.max_rounds = Some(5);
        let account = test_account();
        let base_sync = base_sync_options();
        let runner = WatchRunner {
            store: &store,
            ping_transport: &ping,
            sync_transport: &sync,
            account: &account,
            options: &opts,
            base_sync: &base_sync,
            resolved_targets: None,
        };
        let mut recorder = Recorder::default();
        let mut sleeps: Vec<Duration> = Vec::new();
        runner
            .run_with_sleep(&mut recorder, &mut |duration| sleeps.push(duration))
            .expect("run");
        assert_eq!(
            sleeps,
            vec![
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(2),
            ]
        );
        assert_eq!(recorder.warnings.len(), 3);
        assert_eq!(ping.requests().len(), 5);
        assert!(sync.requests().is_empty());
        assert_eq!(recorder.events.len(), 1);
    }

    #[test]
    fn once_network_error_returns_immediately_without_retry() {
        let db = TempDb::new("once-network");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![net_err("boom")]);
        let sync = MockTransport::new(vec![]);
        let account = test_account();
        let base_sync = base_sync_options();
        let opts = options(&[], false, true);
        let runner = WatchRunner {
            store: &store,
            ping_transport: &ping,
            sync_transport: &sync,
            account: &account,
            options: &opts,
            base_sync: &base_sync,
            resolved_targets: None,
        };
        let mut recorder = Recorder::default();
        let mut sleeps: Vec<Duration> = Vec::new();
        let err = runner
            .run_with_sleep(&mut recorder, &mut |duration| sleeps.push(duration))
            .unwrap_err();
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        assert_eq!(err.exit_code(), 4);
        assert!(sleeps.is_empty());
        assert_eq!(ping.requests().len(), 1);
        assert!(recorder.warnings.is_empty());
    }

    #[test]
    fn non_network_ping_errors_are_not_retried() {
        let db = TempDb::new("auth-no-retry");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[]);
        let ping = MockTransport::new(vec![MockReply::Err(Error::Auth("denied".to_string()))]);
        let sync = MockTransport::new(vec![]);
        let mut opts = options(&[], false, false);
        opts.max_rounds = Some(3);
        let err = run_runner(&store, &ping, &sync, &opts).unwrap_err();
        assert!(matches!(err, Error::Auth(_)), "got {err:?}");
        assert_eq!(ping.requests().len(), 1);
        assert!(sync.requests().is_empty());

        // 协议/解析错误同样不重试。
        let ping = MockTransport::new(vec![ok(vec![0x03, 0x01, 0x6a, 0x00, 0x00, 0x0d, 0x45])]);
        let err = run_runner(&store, &ping, &sync, &opts).unwrap_err();
        assert!(matches!(err, Error::Protocol(_)), "got {err:?}");
        assert_eq!(ping.requests().len(), 1);
    }

    #[test]
    fn sync_network_error_is_not_retried_as_ping() {
        let db = TempDb::new("sync-network");
        let store = Store::open(&db.path).unwrap();
        seed_folders(&store, &[("1", "收件箱", 2)], &[("1", "10")]);
        let ping = MockTransport::new(vec![ok(ping_changes(&["1"])), ok(ping_status("1"))]);
        let sync = MockTransport::new(vec![net_err("sync down")]);
        let mut opts = options(&[], false, false);
        opts.max_rounds = Some(2);
        let err = run_runner(&store, &ping, &sync, &opts).unwrap_err();
        assert!(matches!(err, Error::Network(_)), "got {err:?}");
        assert_eq!(ping.requests().len(), 1, "must not loop after sync error");
    }

    #[test]
    fn next_backoff_doubles_and_caps_at_30s() {
        assert_eq!(next_backoff(Duration::from_secs(2)), Duration::from_secs(4));
        assert_eq!(next_backoff(Duration::from_secs(4)), Duration::from_secs(8));
        assert_eq!(
            next_backoff(Duration::from_secs(8)),
            Duration::from_secs(16)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(16)),
            Duration::from_secs(30)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(30)),
            Duration::from_secs(30)
        );
        assert_eq!(
            next_backoff(Duration::from_secs(100)),
            Duration::from_secs(30)
        );
        assert_eq!(INITIAL_RETRY_BACKOFF_SECS, 2);
        assert_eq!(MAX_RETRY_BACKOFF_SECS, 30);
    }

    fn sample_summary() -> FolderSyncSummary {
        FolderSyncSummary {
            folder_id: 1,
            folder: "收件箱".to_string(),
            server_id: "1".to_string(),
            folder_type: 2,
            adds: 2,
            updates: 1,
            deletes: 3,
            pages: 4,
            final_sync_key: Some("12".to_string()),
            hit_max_pages: false,
            rebootstrapped: false,
        }
    }

    #[test]
    fn event_json_lines_are_single_line_valid_json() {
        let started = WatchEvent::Started {
            heartbeat: 60,
            folders: vec![WatchFolder {
                server_id: "1".to_string(),
                name: "收件箱".to_string(),
            }],
        };
        let line = event_json_line(&started).expect("json");
        assert!(!line.contains('\n'));
        let value: serde_json::Value = serde_json::from_str(&line).expect("parse");
        assert_eq!(value["event"], "started");
        assert!(value["heartbeat"].is_u64());
        assert_eq!(value["heartbeat"], 60);
        assert_eq!(value["folders"][0]["server_id"], "1");
        assert_eq!(value["folders"][0]["name"], "收件箱");

        let sync_event = WatchEvent::Sync {
            folder_server_id: "1".to_string(),
            summary: sample_summary(),
        };
        let line = event_json_line(&sync_event).expect("json");
        assert!(!line.contains('\n'));
        let value: serde_json::Value = serde_json::from_str(&line).expect("parse");
        assert_eq!(value["event"], "sync");
        assert_eq!(value["folder_server_id"], "1");
        assert_eq!(value["summary"]["folder"], "收件箱");
        assert_eq!(value["summary"]["server_id"], "1");
        assert_eq!(value["summary"]["adds"], 2);
        assert!(value["summary"]["adds"].is_u64());
        assert_eq!(value["summary"]["updates"], 1);
        assert_eq!(value["summary"]["deletes"], 3);
        assert_eq!(value["summary"]["pages"], 4);
        assert_eq!(value["summary"]["final_sync_key"], "12");
        assert_eq!(value["summary"]["rebootstrapped"], false);

        let no_changes = event_json_line(&WatchEvent::NoChanges).expect("json");
        assert_eq!(no_changes, r#"{"event":"no_changes"}"#);
    }

    #[test]
    fn human_formatters_include_folders_heartbeat_and_counts() {
        let folders = vec![WatchFolder {
            server_id: "1".to_string(),
            name: "收件箱".to_string(),
        }];
        let started = format_started_human(60, &folders);
        assert!(started.contains("收件箱"), "{started}");
        assert!(started.contains("(1)"), "{started}");
        assert!(started.contains("heartbeat=60s"), "{started}");
        let line = format_sync_human(&sample_summary());
        assert!(line.contains("收件箱 (1)"), "{line}");
        assert!(line.contains("adds=2"), "{line}");
        assert!(line.contains("updates=1"), "{line}");
        assert!(line.contains("deletes=3"), "{line}");
        assert!(line.contains("pages=4"), "{line}");
    }
}
