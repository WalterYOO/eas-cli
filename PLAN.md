# eas-cli 开发计划

- 状态：草案 v0.3（2026-12-23）
- 设计依据：[DESIGN.md](DESIGN.md)
- 原则：**先解锁后续、先做不确定性最大的、先做验证成本最低的**；每个阶段都有可执行的验收命令，没过验收不算完成。

---

## 总览

| 阶段 | 目标 | 状态 | 验收（一句话） |
|---|---|---|---|
| P0 | 协议 spike（Python） | ✅ 已完成 2026-12-21 | FolderSync / Sync / ItemOperations / SendMail 全部通 |
| P1 | 工程骨架 + WBXML codec | ✅ 已完成 2026-12-22 | `cargo test` 用 spike 夹具解码通过 + 编码字节比对 |
| P2 | HTTP transport + FolderSync | ✅ 已完成 2026-12-22 | `eas-cli folders` 列出 7 个文件夹 |
| P3 | Sync + 本地库 + `list`/`read` | ✅ 已完成 2026-12-22 | `sync` 同步 Inbox 200 封左右；`list` / `read` 正常显示 |
| P4 | 附件（列表 + 下载） | ✅ 已完成 2026-12-22 | 下载附件字节数与服务器一致、PKCS7 魔数正确 |
| P5 | 发信（raw MIME + 附件） | ✅ 已完成 2026-12-22 | `send` 给自己发信，Inbox 同步可见 |
| P6 | 邮件状态变更（已读/移动/删除） | ✅ 已完成 2026-12-22 | 三种操作后服务器侧同步回读验证 |
| P7 | 增量同步完善 + 本地搜索 + 杂项 | ✅ 已完成 2026-12-22 | 二次 `sync` 只拉变化；`search` 有结果 |
| P8 | S/MIME 解密/验签 | ✅ 8a/8b 完成 2026-12-22（钥匙串解密 + 真实公司 pfx 签名+加密实测通过） | 用钥匙串身份解密 smime.p7m 并打印正文 |
| P9 | 凭据/配置收尾 + 发布 | ✅ 已完成 2026-12-22 | `login` 存 Keychain；README/帮助完整 |
| P10 | Windows 兼容 | ✅ 10a–10d 完成 2026-12-22（两平台测试与构建全绿；`<windows-test-host>` 交互式桌面会话下的真实联网/Credential Manager/原生证书库 S/MIME 全链路验收通过） | Windows 上 `login → sync → read → send`、原生证书库 S/MIME、两种配置路径通过；macOS 现有测试不回归 |
| P11 | 草稿功能（创建/编辑/发送/删除） | 🔄 P11a 已完成（2026-12-23）；P11b 待开始 | `draft new → sync/list/read → draft edit → draft send 自发自收 → draft delete` 全链条服务器回读一致 |
| P12 | 读信展示双模式（human / `--agent`）+ `--open` 可视化预览 | 📝 设计已写入并按七轮 Codex 审查修订（2026-12-23）；待开始 | 默认 human 终端富文本、`--agent` 结构化 JSON（表格为行列）、`--open` 浏览器完整邮件页（头信息+附件+内嵌图） |

> 依赖链：P1 → P2 → P3 → {P4, P5, P6} → P7 → P8 → P9 → P10 → P11。P10a/P10b 可并行，P10c 依赖 P10a。P11a（协议 spike，主控联网）先于 P11b（开发 worker 离线实现）与 P11c（主控真实验收）。P12 依赖 P3/P4/P8（读信/附件/S/MIME 管线），与 P11 互不依赖：12a/12b（`smime.rs` 内层 MIME、`html_doc.rs` 独立模块）可先并行开发；涉及 `cli.rs`/`main.rs`/`service/read.rs` 的 12c–12f 需在 P11b 集成后的 main 上开发，或先冻结接口后 rebase；P12 合并前 rebase 到 P11b 集成后的 main，冲突文件串行合入。

---

## P0 · 协议验证 spike（已完成）

结论回顾（详见 DESIGN.md §2）：

- [x] OPTIONS：`MS-ASProtocolVersions: 2.0,2.1,2.5,12.0`，`MS-Server-ActiveSync: 8.1`
- [x] Basic 认证 + 专用密码；**无需 Provision**
- [x] FolderSync（SyncKey=0）→ 7 个文件夹（收件箱 id=1 等）
- [x] Sync bootstrap（key=0 → key=1）→ 取邮件（WindowSize 5/25/50 分页）；3 个月过滤（FilterType=6）共 171 封
- [x] 正文 `AirSyncBase.Body`（Truncated 标记）；ItemOperations Fetch 取全文
- [x] 附件 FileReference；ItemOperations Fetch 返回 base64 → 2665 字节 PKCS7
- [x] SendMail 12.0（raw message/rfc822 + `SaveInSentItems=1`）→ 200 空 body；Inbox 同步确认收到测试信
- [x] Search 返回 Status=3（不可用，改本地搜索）
- [x] 钥匙串有 2 个 S/MIME 身份（P8 已验证钥匙串解密）
- [x] `ResolveRecipients` + `CertificateRetrieval` 可从 GAL 取收件人证书（3 位同事各 1 张、EXAMPLE-CA 签发、含 E-mail Protection + Key Encipherment；外部地址无 Response；必须每个收件人一个 `<To>` 元素）→ `spike6.py`

产物：`<local-spike-dir>/`（`spike.py`~`spike5.py`、`responses/`、`ref/pyactivesync`）

---

## P1 · 工程骨架 + WBXML codec

**目标**：`cargo new` 出项目；WBXML 编解码独立可测；不碰网络。

任务：
- [x] `Cargo.toml` 依赖：clap, ureq, rusqlite(bundled), serde, serde_json, toml, chrono, mail-builder, base64, keyring(or security CLI), thiserror, anyhow, dirs；dev-deps 视需要
- [x] 模块骨架：`main.rs / cli.rs / config.rs / error.rs / wbxml/* / eas/* / store/* / service/* / mime.rs`
- [x] `wbxml/tokens.rs`：抄录 MS-ASWBXML 全量 token 表（至少 AirSync、Email、FolderHierarchy、AirSyncBase、ItemOperations、Provision、Move、Ping、Settings、ComposeMail；Search/GAL 可略）
- [x] `wbxml/writer.rs`：`WbxmlNode` 树 → bytes（SWITCH_PAGE/STR_I/OPAQUE/END、mb_uint、0x40 内容位）
- [x] `wbxml/reader.rs`：bytes → 通用 DOM（未知 token 不崩）
- [x] 测试夹具：从 `<local-spike-dir>/responses/` 拷贝**干净样本**（去掉真实邮件内容，或本地 dev-only fixture）到 `tests/fixtures/`
- [x] 单测：
  - [x] 解码 `foldersync_raw.wbxml` → 7 个文件夹、各字段正确
  - [x] 解码 `sync_items.wbxml` / `sync_page2.wbxml` → SyncKey、MoreAvailable、Add 数量、Subject/DateReceived/Body/Attachment 字段（`foldersync_raw` / `sync_bootstrap` 真实夹具；Sync / ItemOperations 暂用硬编码跨页合成样本，真实邮件夹具 P3 脱敏后接入）
  - [x] 解码 `itemops_fetch_body.wbxml` / `itemops_fetch_attachment.wbxml`（同上，暂用合成 roundtrip；真实响应在 P3/P4 接入）
  - [x] 编码回环：同构 Node 树编码 → 解码等值；手写 FolderSync 请求编码与 spike 发送字节比对
  - [x] mb_uint 边界（0、127、128、16384…）

**验收**：`cargo test` 全绿；`cargo build` 无警告（或已清理）。

**风险**：token 表抄错 → 用 spike 夹具直接验证解码字段；编码用实测请求字节核对。

---

## P2 · HTTP transport + FolderSync

**目标**：CLI 能跑通「配置 → OPTIONS → FolderSync → 打印文件夹」。

任务：
- [x] `config.rs`：读写 `~/.config/eas-cli/config.toml`（email/server/device_id/device_type/sync 参数）；首次生成 device_id
- [x] `keychain.rs`：读密码（`EAS_PASSWORD` env → Keychain）；`login` 时写入 Keychain（密码输入不回显，或 `--password-stdin`）
- [x] `eas/transport.rs`：POST（query 参数、headers、Basic auth、超时、幂等重试）；OPTIONS
- [x] `eas/status.rs`：Status 码枚举 + 可读错误（先覆盖 1 与常见错误，未知原样打印）
- [x] `eas/folder_sync.rs`：编码请求 + 解析响应 → `Vec<Folder>`
- [x] `cli.rs`：`login` / `whoami` / `folders` 子命令（含 `--json`）
- [x] 错误信息脱敏（不打印 Authorization）

**验收记录（2026-12-22，主控实测）**：`login`（stdin 传密码，写 Keychain+config）、`whoami`、`folders`（7 行）、`folders --json | jq` 均通过；ureq 2 默认 webpki-roots 即可验证公司网关证书链（无需 native-certs）。独立审查两轮（无 blocker/should-fix）。

**验收**：
```
eas-cli login --email alice@example.com --server mail.example.com
eas-cli folders          # 7 行：收件箱(1)/草稿箱(2)/已发送(3)/已删除(4)/垃圾邮件(5)/CONTACTS/CALENDAR
eas-cli folders --json   # JSON 可 jq 解析
```
（密码从 Keychain / EAS_PASSWORD 读取，不在命令行出现）

**风险**：ureq TLS 根证书（公司网关证书链）→ 用系统证书或 rustls-platform-verifier；失败时先 `curl` 对照。

---

## P3 · Sync + 本地库 + `list` / `read`

**目标**：把邮箱同步到本地 SQLite 并浏览、读正文。

任务：
- [x] `store/schema.rs`：按 DESIGN.md §5.1 建表；打开/迁移
- [x] `eas/sync.rs`：编码 Sync 请求（SyncKey / CollectionId / WindowSize / Options: FilterType, MIMESupport, BodyPreference）；解析响应（SyncKey、MoreAvailable、Commands.Add/Change/Delete、ApplicationData 字段、AirSyncBase.Body/Attachments）
- [x] `service/sync.rs`：bootstrap（key=0 → 新 key）→ 循环翻页（上限 `max_pages`）→ upsert message/attachment → 每页先存 SyncKey；处理 key 失效重 bootstrap
- [x] `service/read.rs`：`read <id>` → 若 `body_state != full` 且截断 → ItemOperations Fetch 全文（TruncationSize 50000）→ 更新 DB → 输出
- [x] `store` 查询：`list`（folder、unread、limit、search LIKE、排序 received_at DESC）
- [x] `cli.rs`：`sync`（`-f`/`--all`）、`list`、`read`
- [x] 测试：sync 请求编码字节比对（对 spike 请求）；store upsert 幂等单测

**验收**：
```
eas-cli folders | grep 收件箱
eas-cli sync                 # 页码范围应 >= 150 封（3 个月窗口）；打印新增数/SyncKey
eas-cli list -n 20           # 表格：id/日期/发件人/主题/已读
eas-cli list --unread -n 10
eas-cli read <id>            # 打印 From/To/Subject/Date + 正文；截断的能自动取全文
```
- 连续两次 `sync`：第二次 `adds` 应为 0 或极少（增量）
- 校验：随机挑 3 封，与网页/手机端内容一致（只看标题和正文开头）

**验收记录（2026-12-22，主控实测，隔离 HOME + 独立 DB）**：`sync` 首次 `收件箱 (1): adds=202 updates=0 deletes=0 pages=9 sync_key=109`；二次 `adds=0 pages=1 sync_key=109`；`list -n 20`、`list --unread`、`list --json | jq` 正常；`read` 全文直接显示，部分正文（id 3：2809→3496 字符）自动 Fetch 补全；S/MIME 邮件 `read` 给出加密提示且不再误标 full/不再自动联网 Fetch（修复后行为）。202 封中 93 封缺正文全部为 `smime.p7m`（S/MIME 加密），属预期。独立审查两轮：第一轮 1 blocker（Change 部分字段覆盖丢数据）+ 4 should-fix，已修复（PresentFields 合并、full 不降级、截断/空 Data 标记、重 bootstrap 握手、合成原始夹具与回滚测试）；复审通过（156 tests）。

**风险**：HTML-only 邮件正文为空（Spike 中空正文均为 S/MIME 加密，普通 HTML 邮件尚未专测）→ 本阶段专门挑一封 HTML 邮件验证，必要时加 `Type=2`(HTML) 或 `MIMESupport` 回退。

---

## P4 · 附件

任务：
- [x] `eas/item_ops.rs`：Fetch by FileReference（AirSyncBase 页）→ base64 解码 → bytes
- [x] `service`：`attachments <id>` 列表（display_name/size/file_reference）；`download <id> <attach-id> [-o PATH]`
- [x] 落盘：`~/Library/Application Support/eas-cli/attachments/<server_id_safe>/<display_name>`，更新 `attachment.local_path`；重名处理
- [x] 输出安全：文件名 sanitize（禁止 `/`、`..`）

**验收**：
```
eas-cli attachments <msg-id>        # 列出 smime.p7s / smime.p7m 等
eas-cli download <msg-id> <att-id>  # 输出保存路径与字节数
```
- 取 spike 里的 `smime.p7s`（2665 字节）对比：`file` 识别为 DER/PKCS7，大小一致
- 取一个正常附件（若有）解压/打开验证

**验收记录（2026-12-22，主控实测，隔离 HOME + 独立 DB）**：`attachments 3` 列出 `smime.p7s`（sync 元数据 size 2673）；`download 3 <aid>` 默认落盘到 `attachments/1_<server_id>/smime.p7s`，实际 **2665 字节**、DER 魔数 `30 82 ...`（`openssl cms -cmsout -inform DER` 识别为 `pkcs7-signedData`），更新 DB `local_path`；`-o /tmp/.../custom.p7s --json` 输出 path/bytes=2665/size_mismatch=true 且与默认落盘字节一致；中文附件 `1214周例会工作汇报周例会-会议纪要.docx` 下载 21729 字节、`file` 识别 Microsoft Word 2007+、`unzip -t` 结构正常；Sync 元数据 `EstimatedDataSize` 与实际 Fetch 字节有少量差异（2673 vs 2665；21762 vs 21729），仅产生 size mismatch warning，不影响落盘。独立审查两轮：第一轮 3 should-fix（DB 更新失败/0 行处理、父目录 symlink 逃逸、临时文件误删）+ nits，已修复；复审通过（187 tests）。

---

## P5 · 发信

任务：
- [x] `mime.rs`：用 `mail-builder` 构造纯文本/HTML/带附件 MIME（CRLF、Message-ID、Date、UTF-8 subject）
- [x] `eas/send.rs`：`Cmd=SendMail&SaveInSentItems=1`，`Content-Type: message/rfc822`，raw body POST；200 视为成功
- [x] `service/send.rs` + `cli.rs`：`send --to --cc --bcc --subject (--body|--body-file) [--html] [--attach]...`
- [x] `--dry-run` 打印将发送的 MIME 头部（不真的发）
- [x] 失败不自动重试

**验收**：
```
eas-cli send --to alice@example.com --subject "eas-cli 测试" --body "hello from rust"
eas-cli sync && eas-cli list -n 3     # 能看到自己发的测试信
```
- 带一个附件 + 中文主题再测一次
- 检查 `SaveInSentItems` 是否生效（`sync -f 已发送` 找到副本）；若不生效记录到 DESIGN.md §10

**验收记录（2026-12-22，主控实测，隔离 HOME + 独立 DB）**：`send` 给自己（纯文本中文主题、带中文文件名附件、仅 `--bcc` 自己）均 HTTP 200 成功；`sync` 后 Inbox 新增 3 封（含仅 Bcc 的邮件，证明 Bcc 写入 raw MIME 头后服务器可路由）；附件回读 29 字节内容一致；`--dry-run` 输出含 From/To/Subject/Date/Message-ID/MIME 头且不含 Bcc 地址。**`SaveInSentItems=1` 在本服务器不生效**：`sync -f 已发送` 看不到发送的测试信；额外探测 query 参数位置在尾/首、值 `1`/`true` 均无效，已记录 DESIGN.md §10。独立审查一轮（无 blocker/should-fix，3 条 nit；Bcc 裁定：raw MIME 必须带 Bcc 头以投递，但用户可见输出不泄露地址）。

---

## P6 · 邮件状态变更（已读/移动/删除）

任务：
- [x] `eas/sync.rs` 扩展：`Sync` 请求带 `Commands.Change`（`ApplicationData` 里 `Email.Read`）与 `Commands.Delete`（`DeletesAsMoves`）
- [x] `eas/move.rs`：`MoveItems`（page 5）`Move{SrcMsgId, SrcFldId, DstFldId}` + 响应 Status
- [x] CLI：`mark <id> --read|--unread`、`move <id> <folder>`、`delete <id> [--permanent]`
- [x] 本地 DB 同步更新

**验收**（每项都要服务器回读确认）：
```
eas-cli mark <id> --read   &&  eas-cli sync && eas-cli list --json | grep <id>   # read=true
eas-cli move <id> 垃圾邮件 &&  eas-cli sync -f 垃圾邮件 && eas-cli list -f 垃圾邮件 | grep <id>
eas-cli delete <id> && eas-cli sync && 确认从 Inbox 消失
```
- 注意：Sync 变更请求用当前 SyncKey，成功后必须更新本地 SyncKey

**验收记录（2026-12-22，主控实测，隔离 HOME + 独立 DB）**：用新发的测试信逐项实测并 Python 全量 Sync 回读服务器状态确认：
- `mark <id> --read` / `--unread`：响应逐项 `Status=1`、SyncKey 保存，本地 read 更新；服务器回读 `Email.Read=1/0` 一致。
- `move <id> 垃圾邮件`：MoveItems 返回 `Status=3`、`DstMsgId=5:<后缀>`；本地行移入垃圾邮件（附件/正文保留）；`sync -f 垃圾邮件` 正常；服务器回读 Junk 有、Inbox 无；再 move 回 `收件箱`（`DstMsgId=1:<后缀>`）回读 Inbox 有、Junk 无。
- `delete <id>`（`DeletesAsMoves=1`）：本地行 relocate 到已删除为 `4:<后缀>`；`sync` Inbox 收到 `deletes=1`；服务器回读 Deleted 有、Inbox 无。
- `delete <id> --permanent`（在已删除文件夹，`DeletesAsMoves=0`）：本地行删除；服务器回读三个文件夹均无。
独立审查两轮：第一轮 2 should-fix（顶层 Status 被 Collection Status 吞掉、成功响应缺 SyncKey 静默沿用）+ 3 nit，已修复（保留双 Status 严格校验、要求响应非空 SyncKey、已删除文件夹软删不 no-op、网络错误测试、本地校验先于凭据解析）；复审通过（273 tests）。

---

## P7 · 增量同步完善 + 本地搜索 + 杂项（已完成）

任务：
- [x] 增量同步：每天/多次 `sync` 只拉变化；正确应用 Change/Delete；冲突/失效 key 自动 re-bootstrap
- [x] `sync --all`：遍历所有邮件类型文件夹（2,3,4,5,12 等）
- [x] 未读数统计（`folders` 显示总数/未读）
- [x] `search <query>`：subject/from/body LIKE（可选 FTS5）
- [x] 同步进度/耗时提示；`--quiet` 静默供 cron
- [x] 日志脱敏检查

**验收**：新邮件到达后（发一封测试信）`sync` 增量只返回新 1 封；`search` 命中；`--json` schema 稳定。

**验收记录（2026-12-22，主控实测，隔离 HOME + 独立 DB）**：
- `folders`：人读为 5 列 tab 表（含总数/未读），JSON 带数字 `total`/`unread`；与 SQLite 直接统计一致（收件箱 214/14、已发送 12/0，其余 0）；无 DB 时不创建、不报错、计数为 0。
- `search`：`"P5"` 跨文件夹命中并带 `folder_server_id`/`folder_name`；`-f`/`--unread` 过滤生效；字面量 `%` 仅命中实际含 `%` 的 25 封（`escape_like` 正确）；空文件夹/无结果退出 0、JSON 为 `[]`；空 query 由 clap 拒绝（退出码 2）。
- `sync`：正常模式 stdout 输出摘要、stderr 输出进度；JSON 含数值 `elapsed_ms`；`--quiet` 时 stdout/stderr 均为空；`--quiet --json` 仍输出合法 JSON 且 stderr 为空；`sync --all` 遍历 5 个邮件文件夹并落库。
- 离线检查：`cargo fmt --check`、`cargo build --offline --locked`、`cargo test --offline --locked`（286 passed）、`cargo clippy --offline --locked --all-targets -- -D warnings` 全通过。
- 独立审查一轮：结论可合入，无 blocker/should-fix；5 条 nit（`sync --all` 每行重复总耗时、`--quiet` 仅 sync 生效、search 未按邮件文件夹类型过滤、SQLite LIKE 仅 ASCII 大小写不敏感、反斜杠/注入型 query 测试缺口）记录不改，均为文档化行为或可选改进。

---

## P8 · S/MIME：收信解密/验签 + 发信签名/加密

### 8a 收信：解密 / 验签（已完成 2026-12-22）

任务：
- [x] 检测：Sync 到的附件含 `smime.p7m`（加密）/`smime.p7s`（签名）→ `message.smime` 标记
- [x] `smime.rs`：对加密消息：下载 p7m → 调 `security cms -D -i <file>`（读取 keychain 身份）→ 解出的 MIME 解析正文显示
  - 已同时实现 `[smime] pfx_path` + 环境变量密码的非交互 openssl 后端（优先于 `security cms`）
  - 若 `security cms` 不可行/想用原生 API → 评估 `security-framework` / `objc2-security` CMSDecoder
- [x] `read <id>` 遇到 S/MIME 时自动解密展示（失败则显示原附件 + 提示）；`smime show <id>` 聚焦输出；`--json` 增 `smime` 字段
- [x] 处理钥匙串授权弹窗（首次访问身份可能需要用户点允许 / 输入密码）→ 文档说明（错误提示含处理指引）

**验收**：
```
eas-cli sync && eas-cli list | head
eas-cli read <smime-encrypted-msg-id>   # 打印解密后的正文
```
- 对 spike 里的 `1:1:1tbiEXAMPLEID`（smime.p7m 39498B）实测
- 签名邮件（p7s）显示验签结果

**验收记录（2026-12-22，主控实测，隔离 HOME + 独立 DB）**：
- 真实 sync 214 封：检测标记正确（93 encrypted / 19 signed / 102 普通）；`read` 不再出现旧 "supported in P8" 文案。
- 真实签名邮件 `read 3`/`read 5`/`smime show 3 --json`：正确展示正文与签名者证书摘要（dave@example.com / eve@example.com），验签返回 `verification_failed`（EAS `Body` 是提取文本而非原始签名 MIME 实体，无法用 Body 复现签名原文），不冒充 valid。
- 隔离 HOME 下 `read 1` 路径走到 `security cms -D`，因找不到登录钥匙串报解码错误，错误信息清晰且不泄露敏感内容，DB 未被改写。
- 真实钥匙串解密联调（2026-12-22，正常 HOME + 用户在场授权钥匙串）：
  - `read 1 --json` exit 0：`smime.kind=encrypted`、`status=decrypted`，`body_text` 3611 字符（85 行）；`read 1` human 输出 S/MIME 状态行与解密正文；`smime show 1` / `smime show 1 --json` exit 0（JSON 为 `{message, smime, fetched, fetch_warning}`）。
  - 抽查 `read 2/4/6/7/8/12` 全部 exit 0：`2/6/7/8/12` 内层为 signedData → `decrypted_and_verified`，正确提取签名者证书摘要（`notify@example.com`、`bob@example.com`、`bob@example.com`），未配置 `ca_file` 时 warning 标注未校验证书链；`4` 为普通加密 MIME → `decrypted`。最大件 `id=12`（附件 13.5MB）约 17.9s 完成解密+验签。
  - 实际输出中 warning 被重复拼接两次（`certificate chain was not verified (...) ; certificate chain was not verified (...)`）：根因是 `inspect_decrypted_payload` 把 `verify.warning` 同时复制进 `InspectedPayload.warning`，而 `handle_encrypted` 又 `combine_warning` 追加一次；修复提交 `9d686e5` 将 payload 解析 warning 与验签 warning 分离，并新增 4 个回归测试（警告仅出现一次；解析失败 warning 仍保留）。
- 独立审查两轮：第一轮 2 should-fix（`0` 开头明文误判 DER、过时文案）+ 4 nit，全部修复（严格 DER sniff、文案、附件名匹配、fetched 语义、pkcs12 `-legacy` 回退 + `cms -binary`、signer 按 issuerAndSerialNumber 匹配）；复审通过（338 tests，无 blocker/should-fix）。

### 8b 发信：签名 + 加密（已完成 2026-12-22）

任务：
- [x] `eas/resolve.rs`：`ResolveRecipients` 请求/响应（**每个收件人一个 `<To>` 元素**；`Options{CertificateRetrieval=1, MaxCertificates}`；解析 `Recipient/Certificates/Certificate` base64 DER）
- [x] `service/certs.rs`：收件人证书查找/校验/缓存（`cert_cache` 表）
  - 流程：cache → 未命中查 GAL → 写入 cache → 仍缺则**报错并列出缺证书地址**（不静默明文）
  - 校验：有效期、EKU `emailProtection`、KeyUsage `keyEncipherment`/`keyAgreement`、证书 email 与地址匹配、多张取最新有效
  - 兜底来源：`cert_cache` 中 `manual`/`signed_mail` 记录参与查找；自身证书缺失时从已配置 pfx 提取 signer cert（`source="pfx"`，不写 cache）
  - 收件人集合 = To + Cc + Bcc + **自己**
- [x] `smime.rs` 发信组装（sign-then-encrypt）：
  - 签名（PKCS#12，非交互、不弹钥匙串）：解出 signer.pem + key.pem（0600）+ 链，`openssl cms -sign -binary -nodetach -md sha256 -signer ... -inkey ... [-certfile chain] -outform DER`。本机样例 `~/path/to/identity.pfx`（SHA-1 `XXXX...` = 钥匙串身份 `<keychain-identity>`）
  - 加密：`openssl cms -encrypt -binary -outform DER -aes128 -recip cert1.pem -recip cert2.pem`（公开证书 PEM）
  - 外层：`application/pkcs7-mime; smime-type=enveloped-data; name="smime.p7m"`（base64）；**Bcc 头写入提交给服务器的外层 MIME 供 EAS 路由**（服务器投递时剥离），CLI/JSON/dry-run 用户可见输出只显示数量不泄露地址
- [x] CLI：`send --sign --encrypt`（含单 `--sign`/`--encrypt`、`--pfx`、`--pfx-pass-stdin`），`certs <email>... [--refresh]` 查询/刷新证书；config `[smime]` 默认（含 pfx 路径/密码来源/`default_mode`）
- [x] 链路验证（2026-12-22，spike7b.py）：发给 alice + bob@example.com；SendMail HTTP 200；Inbox 同步到 `1:1:1tbiEXAMPLEID`（smime.p7m 5049B 附件、正文空）；ItemOperations 取回 = 发出的 p7m；解密 = signedData；`openssl cms -verify`（-noverify 及 -CAfile EXAMPLE-CA 链）均通过
- [x] 真实公司 pfx 联调（2026-12-22）：`send --sign --encrypt --pfx ~/path/to/identity.pfx --pfx-pass-stdin` 发送给本人成功；同步回取后经钥匙串解密+验签得到 `decrypted_and_verified`（签名者 `CN=张三, emailAddress=alice@example.com`，EXAMPLE-CA 签发），配置从 pfx 提取的 CA 文件后证书链校验也通过；测试信已永久删除
- [ ] 端到端验证：用 Apple Mail GUI（钥匙串身份）/对方客户端实际打开确认（本轮用 `security cms -D` 钥匙串解密 + openssl CA 链验证完成自收自发往返，未单独做 Apple Mail 界面操作）

**验收**：
```
eas-cli certs bob@example.com        # 打印 subject/issuer/有效期
eas-cli send --to bob@example.com --subject ... --body ... --sign --encrypt
# Apple Mail 打开：验签通过、正文可读；slack/tests 里用 openssl cms -verify/-decrypt 自测
eas-cli send --to test@example.com ... --encrypt   # 报错并列出缺证书地址
```

**风险**：`security cms` 行为、钥匙串授权、多身份选择；`openssl cms -encrypt` 与 Exchange/Apple Mail 的互操作（算法 AES-128-CBC、编码格式）→ 先手工命令行验证，再写进代码。

**验收记录（2026-12-22，主控实测，隔离 HOME + 独立 DB）**：
- `certs alice@example.com bob@example.com`：真实 GAL 返回两张 EXAMPLE-CA 证书并写 `cert_cache(source='gal')`，human/JSON 字段与指纹正确；`--refresh` 正常；`test@example.com` 返回 missing 原因且 exit 1。
- `send --to alice@example.com --encrypt`：真实 SendMail 成功（exit 0），`sync` 收件箱新增 1 封（`smime.p7m` 813B，AES-128-CBC，收件人 serial 匹配本人证书）；`--dry-run` 显示 Mode: encrypt 且 Bcc 仅显示 `(1 recipients)`。
- `send --sign`：用临时目录合成 pfx（非公司真实密钥）经真实 EAS 发给本人成功；回取 `smime.p7s` 由 `openssl cms -verify -inform DER -noverify` 验证 `CMS Verification successful`，还原内容含原正文/头且 CRLF。
- 缺证书地址：`send --to test@example.com --encrypt` exit 1，stderr 列出 `test@example.com: no ResolveRecipients response (address not found in GAL)`，未调用 SendMail；无 pfx 配置 `--sign` exit 1 并提示配置 pfx_path/--pfx/--pfx-pass-stdin。
- 真实公司 pfx `--sign --encrypt` 联调（2026-12-22）：`send --to alice@example.com --subject "eas-cli realpfx test ..." --body ... --sign --encrypt --pfx ~/path/to/identity.pfx --pfx-pass-stdin --json` exit 0，`mode=sign_encrypt`；`sync -f 收件箱` adds=1，回取消息 `smime=encrypted`、附件 `smime.p7m` 4542B；`read <id> --json` 经钥匙串解密返回 `status=decrypted_and_verified`，签名者 `CN=张三, emailAddress=alice@example.com`（issuer EXAMPLE-CA），解密正文 103 字符（CRLF 归一化后与发送正文一致）；未配 `ca_file` 时 warning 未校验证书链。另从真实 pfx 提取 EXAMPLE-CA 公共证书作为临时 `[smime] ca_file` 重跑 `read <id> --json`：仍为 `decrypted_and_verified` 且 warning 消失，证书链校验通过。`delete <id> --permanent --json` 返回 `item_status=1`、本地删除；测试信已从邮箱移除（`sync` adds=0、DB 无残留）。pfx 密码仅经 stdin 传入子进程，临时 CA/config/输出已清理。
- Apple Mail GUI 打开/对方客户端确认未单独执行；自收自发 + `security cms -D` 钥匙串解密 + openssl CA 链验证已覆盖签名、加密与互操作编码。
- 独立审查两轮：第一轮无 blocker，2 项测试 should-fix（pfx 兜底测试、硬编码 WBXML 夹具）+ nits，已全部修复；复审通过（389 tests，无 blocker/should-fix，仅 2 个非阻塞 nit）。

---

## P9 · 收尾与发布（已完成）

任务：
- [x] `login` 流程打磨（检查已有配置、domain 支持、错误提示）
- [x] `--help` / README（安装、登录、命令示例）
- [x] 退出码规范、错误信息友好化
- [x] `cargo clippy`、`cargo fmt`、单元/集成测试清理
- [x] 可选：release build（`cargo build --release --offline --locked` 通过；README 含安装说明，未制作 brew formula）
- [x] 可选：Ping 长轮询（`watch` 命令）——已实现（2026-12-22，见下方 watch 验收记录）
- [x] 可选：HTML 正文渲染（存 `body_html`，`read --html` 或转文本）——已实现（2026-12-22，见下方 HTML 读信验收记录）

**验收**：新机器上照 README 三步能跑通 `login → folders → sync → list → read → send`。

**验收记录（2026-12-22，主控实测）**：
- 离线五条：`cargo fmt --check`、`cargo build --offline --locked`、`cargo test --offline --locked`（403 单测 + `tests/cli.rs` 4 集成测试）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全通过；release 二进制 `eas-cli 0.1.0`。
- 真实环境冒烟（P9 release 二进制）：`--version`/`--help`；error 路径 `login --email bad` / `--server https://x` exit 1、stdout 空、stderr 带明确提示；缺配置 exit 1 带 `run eas-cli login first`；正常 HOME Keychain 下 `whoami`、`folders` 正常；`list --json`、`read`（含签名邮件 S/MIME 状态行）正常；`send --dry-run` 正常；`sync` 在隔离 HOME 下因钥匙串路径问题按预期鉴权失败（真实 Keychain 可用）。
- 独立审查一轮：可合入，无 blocker/should-fix；4 条 nit（DESIGN §6 旧 `read --html` 已随文档更新修正；测试断言笔误、login 写 Keychain/config 顺序、邮箱小写化残留旧 Keychain 条目为无害边缘）。
- 真实公司 pfx 的 S/MIME 签名+加密联调已实测通过（2026-12-22，见 8b 验收记录）：自收自发 + 钥匙串解密保证 `decrypted_and_verified` + pfx 提取 CA 链验证通过，测试信已删除；真实 p7m 钥匙串解密见 8a 验收记录；Apple Mail GUI 实际打开未单独执行。
- `watch`（Ping 长轮询）验收记录（2026-12-22，主控实测）：
  - 协议探测（临时探针脚本，已清理）：`Status=1` 挂满 60.33s 无变化；`Status=2` 立即返回并列出变化 folder id（实测原始字节作夹具）；心跳合法范围 `60..=8000`（59/30/8001/10000 → Status=5 带 `HeartbeatInterval=8000`）；未知 folder 静默等到心跳返回 1；多 folder 监听正常。
  - 离线五连：`cargo fmt --check`、`cargo build --offline --locked`、`cargo test --offline --locked`（462 passed）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全通过。独立审查两轮：第一轮无 blocker、1 should-fix（Status=2 无已监听变化时空转忙循环）+ 2 nit + 测试缺口，修复 commit `291f9dd`；复审通过。
  - 真实环境：`watch --once --json --heartbeat 60` 首次命中变化并增量同步（adds=1，SyncKey 248）；再次运行等待约 61s 输出 `no_changes`；长驻 `watch --heartbeat 60 --json` 运行中自发给本人发测试信，2s 内收到 `sync` 事件（adds=1，SyncKey 249）；测试信已永久删除（`delete --permanent` item_status=1，重新 `sync` 后收件箱无残留）。
  - 已知非阻塞：Ping HTTP 5xx 按非幂等错误退出；每个变化文件夹各自触发一次 FolderSync。
- HTML 读信验收记录（2026-12-22，主控实测）：
  - 实现：`ItemOperations Fetch` 支持 `BodyPreference Type=2`（truncation 500000）；schema v1→v2 自动迁移新增 `body_html`/`html_state`；`html_text::html_to_text` 纯函数转文本（去 script/style/head/注释、实体解码、块级换行、表格分隔、链接）；默认 `read` 在纯文本缺失/为空时回退 Fetch HTML 并写回转换文本；`read --html` 展示原始 HTML；`--json` 增 `body_html`/`html_state`/`html_fetched`/`html_truncated`/`html_fetch_warning`/`html_fallback_used` 等字段（`list/search --json` 不输出 `body_html`）。
  - 离线：`cargo fmt --check`、`cargo test --offline --locked`（485 passed：474 单测 + 11 CLI）、`cargo build --offline --locked`、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全通过。独立审查两轮：第一轮无 blocker、3 should-fix（`body_html` 暴露到 list/search JSON、畸形 HTML O(n²)、表格单元格粘连）+ nit，修复 commit `b9243b5`；复审通过。
  - 真实服务器（正常 HOME/Keychain）：旧库 `user_version=1` 打开后自动迁移到 `2`，3490 封邮件保留且新列存在；`read --id 835 --html --json` 首次 `html_fetched=true`、`html_state=full`、`body_html` 845 字节（真实服务器支持 Type=2），再次读取 `html_fetched=false` 走缓存；`read --id 2659/3335/3234/3021/271/250 等` 纯文本缺失邮件自动 Fetch HTML 成功并缓存（这些样本 HTML 为纯图片/仅样式/空结构，转文本为空，故 `body_text` 保持 missing；`html_fallback_used` 未触发）；`read --html` 人类可读输出含邮件头与原始 HTML。真实 HTML 含正文的回退转文本路径未找到现成样本，由离线单测覆盖。
  - 已知非阻塞：纯图片/仅样式 HTML 可标 `html_state=full` 但转文本为空（可用 `read --html` 看原始 HTML）；无引号属性含撇号等畸形标签会被当作原文文本；`list/search` SQL 仍 SELECT `body_html` 进内存但不序列化输出。

---

## P10 · Windows 兼容（本地验收通过；远端 CI 待首次 push 验证）

**已确认决策**（2026-12-22）：
- Windows 支持原生证书库 S/MIME（不是只靠 pfx + openssl）。
- Windows 配置路径双支持：`%APPDATA%\eas-cli\config.toml`（canonical）和 `%USERPROFILE%\.config\eas-cli\config.toml`；解析优先级 `--config` > 存在 APPDATA > 存在 `~/.config` > 默认 APPDATA；两者同时存在时用 APPDATA 并在 stderr 提示一次。
- Windows 数据目录（DB/附件）用 `%LOCALAPPDATA%\eas-cli`（`dirs::data_local_dir()`）；macOS/Linux 路径不变。
- 验证机：`<windows-test-host>`（已从 `<windows-test-host>` 通过 `efibootmgr -n 0000` 重启切到 Windows 11 Pro，SSH 直连 `<windows-test-host>` 可用；当前缺少 Rust/MSVC Build Tools，需要先准备环境）。

### 10a 编译与基础跨平台（P0）

任务：
- [x] `src/main.rs`：`AsRawFd`、`libc` 信号/self-pipe/poll、`stty -echo` 抽到 `terminal.rs`，Unix/Windows 分平台；Windows 用 `SetConsoleMode` 隐藏输入 + `SetConsoleCtrlHandler` 恢复回显、退出码 130。
- [x] `src/config.rs`、`src/smime.rs`：Unix 权限代码收进 `#[cfg(unix)]`；抽 `secure_fs.rs`（Windows 依赖每用户 ACL，不设 0600 语义可失败的检查）。
- [x] `Cargo.toml`：`libc` 移到 `target.'cfg(unix)'.dependencies`；新增 Windows 的 `windows-sys` 依赖（console/crypt32/credential 所需 feature）。
- [x] 测试门控：`tests/cli.rs`、`service/attachments.rs`、`smime.rs` 的 `PermissionsExt`/`OsStringExt`/`symlink` 断言按平台 `#[cfg]`；openssl 可用性跳过保留。
- [x] 附件文件名 `sanitize_file_name` 补齐 Windows 规则（`< > : " | ? *`、`CON/PRN/AUX/NUL/COM1-9/LPT1-9`、结尾点/空格、大小写不敏感冲突），两平台统一规则；补 Windows junction/reparse point 安全测试。

**验收**：macOS `cargo fmt --check`、`cargo test --offline --locked`、`cargo clippy --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿；`cargo check --target x86_64-pc-windows-msvc`（本机或 CI）通过。

**验收记录（2026-12-22）**：
- macOS：`cargo fmt --all -- --check`、`cargo test --offline --locked`（单元 476 + CLI 11）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿。
- `<windows-test-host>`：`cargo check --offline --locked` 通过；`cargo test --offline --locked --bin eas-cli` 475 单元测试全绿（CLI 集成测试因数据目录仍写死 macOS 路径，随 10b 修复）。Windows 测试需 `OPENSSL_CONF=NUL`（Strawberry OpenSSL 编译期配置路径无效）。
- 额外修复 Windows 上暴露的跨平台问题：openssl 读取 stdin DER 改传 PEM；`cms -verify` 加 `-binary` 避免 Windows 文本模式改写换行；附件目标已存在时 Windows 用 `MoveFileExW(REPLACE_EXISTING)`；目录检查拒绝所有 reparse point/junction。

### 10b Windows 日常可用

任务：
- [x] 配置路径双支持（§DESIGN 5.2）：解析顺序、两者并存提示、错误文案改用 `USERPROFILE`/`APPDATA`、默认保存 APPDATA；测试覆盖 4 种情形。
- [x] 数据目录：Windows 用 `dirs::data_local_dir()/eas-cli`（DB、attachments）。
- [x] 凭据 `keychain.rs`：新增 `WindowsCredential`（Credential Manager：`CredWriteW`/`CredReadW`，`CRED_TYPE_GENERIC`、`TargetName = eas-cli:<email>`、`CRED_PERSIST_LOCAL_MACHINE`、密码 UTF-16LE blob；`ERROR_NOT_FOUND=1168` 映射 NotFound）；`EAS_PASSWORD` 优先不变；错误文案平台化。
- [x] Windows 终端/路径/文件名行为在真机验证；`fs::rename` 冲突重试（如有需要）。

**验收**：`<windows-test-host>` 上 `login`（交互隐藏密码与 `--password-stdin`）、`whoami`、`folders`、`sync`、`list`、`read`、`download`、`send` 可跑；`APPDATA` 与 `USERPROFILE\.config` 两种配置路径各跑一次，均存在时按 APPDATA 且提示；密码可在凭据管理器看到并被程序读回；macOS 既有行为不回归。

**验收记录（2026-12-22）**：
- macOS：`cargo fmt --check`、单元 478 + CLI 11、`cargo clippy --all-targets -- -D warnings` 全绿。
- `<windows-test-host>`：`cargo test --offline --locked`（单元 478 + CLI 12，含 Windows 配置路径集成测试）与 `cargo clippy --all-targets -- -D warnings`、`cargo build` 全绿（测试需 `OPENSSL_CONF=NUL`）。
- 真机离线验证：仅 `USERPROFILE\.config\eas-cli\config.toml` 时读取 legacy；两者并存时选 `%APPDATA%\eas-cli\config.toml` 且 stderr 提示一次、JSON stdout 干净；仅 canonical 时正常；默认 `%LOCALAPPDATA%\eas-cli\eas.db` 被创建；`login --password-stdin` 空输入给出配置错误且不联网。
- 原始限制（`<windows-test-host>` 仅 SSH 网络登录会话时 Windows 返回 1312 `ERROR_NO_SUCH_LOGON_SESSION`，无法写 Credential Manager）已在交互式桌面会话复验通过：`windows_credential_manager_roundtrip_when_enabled` 通过，真实联网 `whoami`/`folders`/`sync`/`list` 与 `login` 会话可用，详见 10d 验收记录。macOS 端到端回归照旧。

### 10c Windows 原生证书库 S/MIME

任务：
- [x] `src/smime_windows.rs`（`#[cfg(windows)]`）+ trait 抽象：`SmimeBackend::WindowsStore`；未配置 `pfx_path`/`--pfx` 时 Windows 走原生证书库，配置 pfx 仍走 openssl（优先级不变）。
- [x] 身份查找：`CurrentUser\My` 只读打开；有私钥 + 有效期内 + EKU emailProtection（或无 EKU）+ SAN/Subject 匹配账号邮箱；多张取最新 NotAfter；仍不唯一报错并提示 `[smime] cert_thumbprint`（新增可选配置，写进 config 模型与帮助）。
- [x] 收信：`CryptDecryptMessage` 解密；`CryptVerifyMessageSignature` / `CryptVerifyDetachedMessageSignature` 验签；签名者 Subject/Issuer 通过 CMSG_SIGNER_INFO + 证书库取得，不依赖 openssl；`ca_file` 时额外证书链验证，未配置时保持「未校验证书链」语义。
- [x] 发信：`CryptSignMessage`（SHA-256、opaque attached）；`CryptEncryptMessage`（AES-128-CBC，收件人证书沿用 `cert_cache`/GAL）；私钥不导出、不落临时 pfx/key 文件。
- [x] 错误/帮助/JSON `backend` 字段平台化（Windows 错误提示证书库而非钥匙串/keychain）；`SmimeResult` 新增可选 `backend`（`openssl_pfx`/`openssl`/`security_cms`/`windows_store`）。
- [x] 离线单测（证书筛选/消歧/错误映射/优先级，trait mock）；Windows 运行时用临时合成证书验证原生加密/验签/链校验与证书库错误路径并清理（不提交任何证书/私钥）。
- [x] Windows 交互式会话运行时生成临时测试证书并导入 `CurrentUser\My` 私钥，做 `sign`/`decrypt` 成功路径与真实邮件端到端验收（`<windows-test-host>` 仅 SSH 网络登录会话时密钥容器创建被拒，见验收记录；已在交互式桌面会话完成并通过）。

**验收**：`<windows-test-host>` 上导入测试/真实 S/MIME 证书到 `CurrentUser\My` 后：真实加密邮件 `read --json` 解密并验签（`decrypted_and_verified`），`send --sign` / `--encrypt` / `--sign --encrypt` 发给本人后回取并验证；多证书用 `cert_thumbprint` 选中正确身份；无身份/证书过期/签名被篡改时报错与状态正确；macOS `security cms` 与 pfx 路径回归通过。

**验收记录（2026-12-22）**：
- macOS：`cargo fmt --all -- --check`、`cargo test --offline --locked`（单元 498 + CLI 11 = 509）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿；macOS `security cms` 与 pfx 路径既有测试全部通过。
- `<windows-test-host>`：`OPENSSL_CONF=NUL EAS_TEST_WINDOWS_CERT_STORE=1 cargo test --offline --locked`（单元 511 + CLI 12）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --offline --locked --release` 全绿。
- Windows 真机运行时验证（`smime_windows::tests::windows_runtime_tests`，测试时由 openssl 生成合成证书/密钥并在临时目录清理）：原生 `CryptEncryptMessage`（AES-128-CBC）输出可被 openssl `cms -decrypt` 还原；`CryptVerifyMessageSignature` / `CryptVerifyDetachedMessageSignature` 验证 attached/detached 签名（Subject/Issuer/email 提取正确、篡改判 `invalid`、无 `ca_file` 标注未校验证书链）；`ca_file` 链校验通过、错误 CA 判 `invalid` 且保留正文与 warning；三级链测试验证仅凭 `ca_file` 根 + CMS 内嵌中间证书验签通过；错误 EKU（serverAuth）被拒、无 EKU 叶证书按 RFC 5280 通过；`ca_file` 仅含中间 CA、自签但非 CA、Subject=Issuer 但非自签（交叉签名）均报「需自签根 CA」；畸形 CMS 解码失败 fail-closed；`CurrentUser\My` 只读打开与无身份/无效指纹/不存在指纹错误映射；畸形 p7m 解密错误与无身份签名配置错误路径；Windows 受保护 DACL/目录 OI/CI 继承与子文件继承经 PowerShell `Get-Acl` 断言。
- 交互式桌面会话（session 2，PowerShell 由桌面启动）：`windows_credential_manager_roundtrip_when_enabled` 通过；`interactive_store_identity_sign_decrypt_roundtrip_when_enabled` 通过（同邮箱两张合成证书，默认选 NotAfter 最新、`cert_thumbprint` 选另一张；原生签名可被 openssl 验签、openssl 加密可被原生解密、原生加密/解密往返、`ca_file` 链校验、`backend = windows_store`）；`interactive_sign_embeds_intermediate_certificate_when_enabled` 通过（三级链私钥导入后原生签名嵌入中间证书，openssl 仅用根 CA 验签通过）；`interactive_sign_fails_closed_when_intermediate_is_missing` 通过（只导入叶证书时签名报链不完整错误）。测试结束后清理守卫验证 My/CA/Root 中临时证书均不存在、无残留临时目录。
- 真实联网端到端（同账号本人邮箱自发自收，临时合成证书导入 `CurrentUser\My`，临时 `ca_file` + `cert_thumbprint`，测试后永久删除测试信、恢复 `cert_cache`、删除合成证书并确认 `CERT_AFTER=0`）：`folders`（7 个文件夹）、`sync`、`list` 正常；明文带附件 `send` 回取后 subject/body、附件列表、下载内容一致；`send --sign` 回取 `status=verified`、`backend=windows_store`、签名者邮箱正确、正文/主题一致、无 warning；`send --encrypt` 回取 `status=decrypted`、`backend=windows_store`、正文/主题一致、无 warning；`send --sign --encrypt` 回取 `status=decrypted_and_verified`、`backend=windows_store`、签名者邮箱正确、正文/主题一致、无 warning。
- 真实联调发现并修复：仅签名发出的 opaque attached `smime.p7s` 在 EAS 不保存 `body_text` 时，收信路径原先只按 detached 验签而得到 `unverified`；现检测 signedData 内嵌 eContent，改用 opaque 验签并提取内嵌正文，新增离线单测 `signed_message_with_opaque_p7s_verifies_and_extracts_body`。

### 10d Windows CI 与验收环境

任务：
- [x] 准备 `<windows-test-host>` 开发环境（Rust MSVC 工具链 + VS Build Tools，git/Strawberry OpenSSL 已有；确认 `cargo build` 可编译 `rusqlite`/`ring`）。
  - 2026-12-22 已准备：VS 2022 Build Tools 已存在；Rust 1.98.1 `x86_64-pc-windows-msvc`（含 rustfmt/clippy）已安装，`rustc` hello world 经 MSVC 链接通过。Windows 主机直连 crates.io/static.rust-lang.org 受限，工具链由 Mac 经 rsproxy 中转；依赖通过本地离线 vendor 目录构建（见验收记录）。
- [x] CI 增加 `windows-latest`（fmt/clippy/test/build），macOS 保持不变（如暂无 CI 则补最小 workflow）。
- [x] `<windows-test-host>` 真机验收记录写入 PLAN/CHANGELOG；文档更新 README（平台说明、Windows 安装/证书导入/配置路径）、DESIGN、AGENTS 项目描述。

**验收**：Windows CI workflow 已配置（远端待首次 push 后确认全绿）；`<windows-test-host>` 上本地等价命令与完整验收结果已记录；macOS 既有测试全绿；无凭据/证书/私钥进入仓库。

**验收记录（2026-12-22）**：
- CI：新增 `.github/workflows/ci.yml`，矩阵 `macos-latest` + `windows-latest`，步骤为 `cargo fmt --all -- --check`、`cargo clippy --all-targets --locked -- -D warnings`、`cargo test --locked`、`cargo build --locked --release`；Windows 设置 `OPENSSL_CONF=NUL` 与 `EAS_TEST_WINDOWS_CERT_STORE=1`。交互式桌面测试（`EAS_TEST_WINDOWS_CREDENTIALS=1` / `EAS_TEST_WINDOWS_INTERACTIVE=1`）不在 CI 启用，按人工验收执行。仓库按约定不执行 `git push`，workflow 尚未在 GitHub 远端实际运行（远端 CI 结果待首次 push 后确认）；上述等价命令已在本机 macOS 与 `<windows-test-host>` 本地全绿。
- `<windows-test-host>`（Windows 11 Pro，SSH 直连）：Rust 1.98.1 `x86_64-pc-windows-msvc`（rustfmt/clippy 齐备）+ VS 2022 Build Tools + Strawberry OpenSSL 3.6.1；用户级 `.cargo/config.toml` 指向项目旁本地离线 vendor 目录（不入库）。
- `<windows-test-host>` 命令与实际结果：`OPENSSL_CONF=NUL EAS_TEST_WINDOWS_CERT_STORE=1 cargo test --offline --locked`（交互式桌面会话以 `EAS_TEST_WINDOWS_INTERACTIVE=1 EAS_TEST_WINDOWS_CREDENTIALS=1 --test-threads=1` 运行）→ 单元 511 passed + CLI 集成 12 passed；`cargo clippy --offline --locked --all-targets -- -D warnings` → 0 警告；`cargo build --offline --locked --release` → 成功；`target\release\eas-cli.exe --version` → `eas-cli 0.1.1`，`version --json` 正常，`send --help` 输出 Windows 证书库与 `cert_thumbprint` 说明。
- macOS：`cargo fmt --all -- --check`、`cargo test --offline --locked`（单元 498 + CLI 11 = 509）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿。
- 交互式桌面会话复验（2026-12-22）：Credential Manager 往返测试、原生证书库签名/解密运行时测试、签名嵌入中间证书测试、缺中间证书 fail-closed 测试、交互 `login`、真实联网 `folders`/`sync`/`list`/明文带附件 `send`→回取/下载/删除，以及 `sign`/`encrypt`/`signencrypt` 三种 S/MIME 自发自收全链路全部通过（明细见 10b/10c 验收记录）；临时合成证书/测试信已清理，清理守卫验证 My/CA/Root 无残留测试证书。
- Codex 代码审查及整改（2026-12-22，三轮及复审补漏）：第一轮修复 opaque signedData 被外部 body 跳过、Windows 链校验缺 emailProtection/内嵌中间证书/AIA 联网、签名未嵌入中间证书、多签名者未拒绝、错误码混淆等问题；第二轮进一步修复创建时原子应用受保护 DACL 与目录继承、签名链失败/链状态检查 fail-closed、ca_file 自签根 CA 判定、无 EKU 边界与文档一致、CMS 解码失败 fail-closed、opaque 空/仅附件正文不回退缓存正文/HTML、BER 不定长 opaque 识别、错误码补充、测试 RAII 清理/清理校验、显式 `-o` 祖先 junction 检查、`--pfx-pass-stdin` 全模式校验与 Ctrl handler 顺序；第三轮继续修复加密邮件内层载荷权威正文传播（含内层 opaque signedData 空/仅附件不回退）、相对显式 `-o` 基于当前目录展开并检查当前目录及祖先、reparse point 拒绝收紧到既有文件 ACL 更新、BER 深度跨层累计与负向断言、私钥容器清理校验与 PowerShell 严格模式、ACL 测试 RAII、终端清理顺序与 EKU 文案。第四轮复审发现清理守卫首次成功时提前返回导致私钥容器校验未执行，已修复并复跑 SSH 交互测试与全量 Windows/非交互检查；第五轮复审结论为无 blocker/should-fix/nit。修复后 macOS（498+11）与 `<windows-test-host>` 非交互/SSH（511+12）检查通过；两项需写 `CurrentUser\Root` 的交互桌面测试在 SSH 会话受环境限制（`certutil -addstore Root` 返回 `ERROR_NOT_SUPPORTED`），已改在交互式桌面会话（session 2）复验通过：全量 511+12 通过、`EXIT_CODE=0`，My/CA/Root 无残留测试证书、无残留临时目录。
- 仓库卫生：无凭据、证书、私钥、真实邮件内容或本机个人路径入库；Windows 真机运行时测试的合成临时证书在测试中生成并清理（不提交）。
- 未完成项：Windows CI 首次远端运行需在有远端权限时触发（本仓库按约定不执行 `git push`）。

---

## P11 · 草稿功能（创建/编辑/发送/删除）

设计依据：[DESIGN.md](DESIGN.md) §4.3「草稿（P11）」、§5.1（schema v3）、§6 CLI。

### 11a 协议 spike（先做；主控联网，隔离测试草稿，完成后清理）

状态：**已完成（2026-12-23）**；完整实测记录见 `docs/eas-notes.md`「P11a 草稿实测（2026-12-23）」，设计已回填 DESIGN.md §2/§4.3/§5.1/§6/§10。

任务：
- [x] 获取草稿箱（Folder Type=3）SyncKey：SyncKey=0 bootstrap 与首次 Sync；确认 Drafts 文件夹的 `FilterType=0` vs `6` 对旧草稿可见性的影响。→ 实测 `FilterType=0` 返回全部 7 封，`FilterType=6` 只返回 2 封；草稿箱必须 `FilterType=0`。`SyncKey=0` bootstrap 返回 key（如 1），失效 key 返回 `Collection/Status=3`、key 0、不应用任何变更。
- [x] Sync Add 草稿：实测**只能**用 `AirSyncBase.Body{Type=4, Data=<完整 RFC822 MIME>}`；仅发 Email Subject/To/Cc 或 Body.Type=1/2 的字段式 Add 响应 `Status=1` 但内容全丢，无 Body 逐项 `Status=5`。`Responses/Add` 回显 `ClientId` + `ServerId` + `Status=1`。MIME 的 Subject/To/Cc/From/body/HTML/附件均被服务器解析保存；空 To/Cc、空 Subject、缺 From、Bcc 头均接受（Bcc 不可读回）；To 多地址读回为逗号分隔单串；`Read=1`、`MessageClass=IPM.Note`；长正文 Sync 截断（TruncationSize=8000 时 Data 7999、`Truncated=1`、EstSize=20000），Fetch 可完整取回；附件经 FileReference Fetch 字节一致（EstSize 偏 1）。
- [x] Sync Change（编辑）：**对草稿内容/附件无效**——字段式、MIME `Body.Type=4`、加 ClientId、带/不带选项均返回 `Status=1` 但 Sync/bootstrap 读回完全未变；仅 `Email.Read=0` 生效。因此编辑改为**替换式**：Sync Add 新 MIME 草稿 + Sync Delete 旧草稿（实测通过）。
- [x] Sync Delete：`DeletesAsMoves=0` 永久删除（`Status=1`，bootstrap 确认消失）；`DeletesAsMoves=1` 移入 Trash（ServerId `4:<后缀>`）可再从 Trash 永久删除。
- [x] 发送草稿流程：确认无独立 send-draft 命令。Add MIME 草稿 → Sync 确认 → raw `SendMail`（`SaveInSentItems=1`，HTTP 200 空 body）→ Sync Delete 草稿（`DeletesAsMoves=0`）→ 草稿箱无残留 → Inbox 同步收到测试信 → 永久删除测试信。
- [x] 增量 Sync：Add 后增量同步返回新草稿 `Commands.Add`（key 递增）；Delete 后增量同步不返回 Delete 事件（本地直接删行）。
- [x] 结果已补进 `docs/eas-notes.md` P11a 小节，并回填 DESIGN.md §2/§4.3/§5.1/§6/§10（验证结论、替换式编辑、Bcc/HTML 类型限制、风险项）。

**验收（spike）**：Add → Sync 读回 → Change（验证 no-op，替换式 Add+Delete 读回一致）→ SendMail → Delete → Sync 同链条结果一致；测试草稿与测试信全部清理（最终校验草稿箱恢复基线 7 封、无 `EAS-SPIKE-P11A-*` 残留，收件箱/已删除无残留）。
脚本（本地 scratch，不入库）：`spike8_draft.py` / `spike8_probe.py` / `spike8_mime.py` / `spike8_change.py` / `spike8_change2.py` / `spike8_incr.py`，日志 `responses/p11a_*.log`。

### 11b 实现（开发 worker；离线）

任务：
- [ ] schema v3：`message.body_is_html INTEGER NOT NULL DEFAULT 0`；`SCHEMA_VERSION=3`；v2→v3 自动迁移（保留旧数据，幂等）；CLI 建草稿时写入该列；同步/补全时按 11a 结论维护（Sync 的 Body.Type 只是请求偏好，不能判定原生 HTML）；迁移/旧库保留测试。
- [ ] `eas/draft.rs`（纯函数，便于单测）：草稿 Sync Add 请求编码——`AirSyncBase.Body{Type=4, Data=<完整 RFC822 MIME，CRLF>}` + 可选 `ClientId`；起草 MIME（Subject/To/Cc/正文纯文本或 HTML/附件 multipart/mixed，按 11a 实测格式）；Sync Delete 请求编码（`DeletesAsMoves=0`）；`Responses/Add{ClientId, ServerId, Status}` / `Responses/Delete{ServerId, Status}` 解析；整体 Status 与 SyncKey 严格校验（失效 key Status=3 不得重放 Add）；WBXML 单测 + 脱敏夹具字节比对。不实现草稿 Change。
- [ ] `service/draft.rs`：草稿箱按 Type=3 解析（不写死 id）；Drafts Sync 强制 `FilterType=0`；SyncKey 缺失时 bootstrap（失败不改本地）；`new`/`edit`/`send`/`delete` 编排；本地 `message` 行插入/更新/删除；TARGET 默认草稿箱顺序序号/--id；正文不全时用 ItemOperations Fetch 补全（HTML 草稿 Type=1 纯文本、Type=2 原始 HTML；纯文本草稿两者一致）；`draft edit` 为**替换式**：Add 新 MIME 草稿成功后再 Delete 旧草稿，新增/删除部分失败语义（新成功旧失败 → 保留新旧本地行并报告 `old_draft_deleted=false`，不自动重试；Add 失败则旧草稿保留）；`draft send` 对带附件草稿按 DESIGN 规则处理（不支持 S/MIME/编辑冲突时拒绝并提示）；无收件人拒发；错误不含正文/凭据。
- [ ] `service/sync.rs`：Drafts 使用 `FilterType=0`；草稿正文类型/截断处理（Sync 截断时按需 Fetch 补全）；按 ServerId upsert，避免本地刚建草稿被覆盖或重复；Delete 无增量事件，本地删除需配合 Sync Delete 响应处理。
- [ ] `draft send`：复用 P5/P8 MIME 与 S/MIME 管线（`--sign/--encrypt/--pfx/--pfx-pass-stdin`、`[smime] default_mode`、`--dry-run`、`--bcc` 仅本次发送且输出不泄露地址）；SendMail 成功后 Sync Delete 草稿（`DeletesAsMoves=0`）；SendMail 失败保留草稿；SendMail 成功但删草稿失败 → exit 0 + `sent=true, draft_deleted=false` + warning、保留本地行、绝不重试 SendMail；Add/Delete 均非幂等不自动重试。
- [ ] CLI：`cli.rs` 新增 `draft new/edit/send/delete`（按 DESIGN §6：new/edit 支持 `--to/--cc/--subject/--body/--body-file/--html/--attach`；edit 支持 `--no-attach`、`--text`；send 支持 `--bcc/--sign/--encrypt/--pfx/--pfx-pass-stdin/--dry-run`；`draft new/edit` 拒绝 `--bcc` 并提示 `draft send --bcc`；`--id`/`--json`）；`main.rs` human/JSON 输出与退出码；JSON 字段覆盖 id/server_id/old_server_id/old_draft_deleted/body_is_html/sent/draft_deleted/warning 等。
- [ ] 文档（协调者在代码集成后更新；开发 worker 不改文档）：README 草稿用法、`skills/eas-cli/SKILL.md` 与 `skills/eas-cli/references/commands.md`（补 `draft new/edit/send/delete` 用法、替换式编辑语义、`--bcc` 限制、草稿箱同步注意点）、CHANGELOG 草稿条目；更新 DESIGN 中与 11a 实测不符的细节。
- [ ] 离线验收：`cargo fmt --all -- --check`、`cargo build --offline --locked`、`cargo test --offline --locked`、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿；测试覆盖新建/替换式编辑（含部分失败）/发送/删除成功与失败、JSON、Bcc 隐私、部分失败不重试、schema 迁移、无效 SyncKey、无收件人/缺本地行拒绝、Drafts FilterType=0；不联网、不用真实凭据、不提交真实邮件夹具。

**验收（离线）**：上述命令全绿且新增测试覆盖；独立审查（review worker，Codex）无 blocker/should-fix 或已复审通过。

### 11c 真实环境验收（主控；联网）

**验收命令**（自发自收，必要时用隔离 HOME/独立 DB）：
```
eas-cli draft new --to alice@example.com --subject "草稿测试" --body "draft body"
eas-cli sync -f 草稿箱 && eas-cli list -f 草稿箱 -n 3
eas-cli draft edit <TARGET> --subject "草稿测试2" --body "edited body"
eas-cli sync -f 草稿箱 && eas-cli list -f 草稿箱 -n 3   # 旧草稿消失、新草稿内容正确
eas-cli draft send <TARGET>          # 纯文本；另测 HTML 草稿与（可选）--sign/--encrypt
eas-cli sync -f 草稿箱 && eas-cli list -f 草稿箱 -n 3
eas-cli draft new --to alice@example.com --subject "待删草稿" --body "x"
eas-cli draft delete <TARGET>
```
- 服务器回读确认：Add/替换式编辑后 Subject/To/Cc/正文（纯文本与 HTML）一致、旧草稿已删除；`draft send` 后收件箱出现邮件、草稿箱无残留、无已删除残留；`draft delete` 永久删除不进已删除。
- 记录实际命令/结果到本节验收记录、CHANGELOG，并补 `docs/eas-notes.md` P11 实测；清理全部测试草稿/测试信并确认。
- 核验 `skills/eas-cli/SKILL.md` 与 `references/commands.md` 的草稿命令/参数/限制与真实 `eas-cli draft --help` 及各子命令帮助一致。
- 独立审查（新 review worker，Codex）审查 P11 提交；按审查 findings 裁决修复后复审。

**验收记录**：待补。

---

## P12 · 读信展示双模式（human / `--agent`）+ `--open` 可视化预览

设计依据：[DESIGN.md](DESIGN.md) §6.1（read 双模式与 `--open`）、§6.1.6（S/MIME 内层 MIME）、§8.1、§3.1/§3.2（模块与依赖）、§2（正文承载格式抽样）。
状态：**设计已写入并按七轮 Codex 审查修订（2026-12-23）；待开始**。设计基于 2026-12-23 本地库 3493 封抽样的结论：HTML 是主要正文承载格式，纯文本为失真降级视图；约 48.5% 邮件为 S/MIME 加密、附件中 46.3% 为内嵌图片（详见 DESIGN §2）。
历史清理边界：真实 spike 邮件主题片段已从工作树移除（DESIGN §8.1 改为 `<redacted-subject>`，自 `aae4bee` 起生效），但其原文仍存在于 main 基线 `3ddf584` 及更早历史，以及本 P12 分支脱敏前提交 `e5db62d`、`efc5a51`、`d94a06a` 的 DESIGN.md 历史中。本轮按约定不重写历史；彻底清除需用户批准并重写所有受影响历史及引用，本文不复述主题内容。

实现前置（协调者，联网）：
- [ ] P12 的 12a/12b 可先并行；涉及 `cli.rs`/`main.rs`/`service/read.rs` 的 12c–12f 基于 P11b 集成后的 main（或先冻结接口后 rebase），合并前 rebase 到 P11b 集成后的 main 并串行合入冲突文件；P12 不新增 SQLite schema（沿用 P11b 后的 schema v3）；12a 内层 MIME 接口先冻结。
- [ ] 联网添加/确认 §3.2 新依赖（HTML5 DOM 解析器 `html5ever` 或等价、`cssparser` 可选、`unicode-width`、`terminal_size`；Windows `windows-sys` 增补 `Win32_UI_Shell`），更新并锁定 `Cargo.toml`/`Cargo.lock`，预热本地 cargo cache 或提交 vendor 配置；离线开发 worker 不再改依赖版本。

### 12a S/MIME 内层 MIME 保留（`smime.rs` 扩展；前置，先做）

任务：
- [ ] 解密（enveloped-data）与验签（signed-data / signed inner）成功后返回 `InnerMime { html, text, inline_parts, attachments, warnings }` 与 `InnerPart { content_id, filename, mime, size, data }`；`InnerPart.data` 始终在内存 `Vec<u8>` 持有（受 `MAX_MIME_TOTAL_BYTES=64 MiB` 限制），命令结束即释放，不落临时文件；不把解密明文写回 DB/日志。
- [ ] MIME 树递归算法（复用 `MAX_MIME_DEPTH=16`，新增 `MAX_MIME_PARTS=1000`、`MAX_MIME_TOTAL_BYTES=64 MiB`，超限停止收集保留已有结果并 warning）：
  - 叶子：`text/html`→`html`（首个非空）、`text/plain`→`text`（首个非空）、`image/*` 或带 `Content-ID`/`Content-Disposition: inline`→`inline_parts`、其余→`attachments`；`filename` 可空。
  - `multipart/alternative`：递归全部子 part，`html`/`text` 各取首个非空；`inline_parts`/`attachments` 合并并按 `(content_id,size,filename)` 去重；旧 `body_text` 仍 plain 优先。
  - `multipart/related`：`start` 参数指定 Content-ID 优先（大小写不敏感、去尖括号）否则第一个子 part 为正文；其余带 Content-ID → `inline_parts`，无 Content-ID → `attachments`。
  - `multipart/mixed`：首个能产生正文的子 part 为正文容器递归；其余按叶子归类；第二份 HTML/文本按附件并 warning。
  - 解密/验签后内层 MIME 中的 `multipart/signed`、opaque signedData（解出 eContent 后）递归视为权威内层；顶层 opaque signedData（结构内含 eContent，文件名可能是 smime.p7s）同样走权威内层；`enveloped-data` 解密后递归；仅无内嵌 eContent 的顶层 detached 签名走外层正文（不经过 `InnerMime` 路径）；`alternative(plain, related(html, cid))` 嵌套树由上述规则覆盖。
  - 只有纯文本时 `html=None` 并标注；只有 HTML 时 `text=None`；CID 去尖括号/空白后精确匹配，未命中做一次 ASCII 大小写不敏感匹配；不回退外层缓存正文/HTML。
- [ ] 旧 `smime` JSON 与 `read --html` 加密行为保持兼容；内层附件在 `--agent` 以统一附件对象字段（`id:null`、`source:"smime_inner"`、`index` 0-based）暴露、在 `--open` 写入预览目录安全文件名（`InnerPart.mime`+扩展名+魔数三者一致且为 png/jpg/jpeg/gif/webp 光栅类型时 `attachment-<n>.<ext>` 并允许头栏链接，否则 `.bin` 且无 `a href`）；`download` 不扩展内层附件寻址（文档说明通过预览目录获取）。
- [ ] 离线测试：加密 HTML+CID 图片+普通附件、纯文本加密、signed inner、验签失败但正文可读、`alternative(plain, related(html, cid))` 嵌套、related 无 CID 附件、mixed 多正文、part/字节上限、CID 大小写/未命中、旧 JSON/HTML 回归。

### 12b HTML 文档 AST 与表格/文本规则（`html_doc.rs`，纯函数）

任务：
- [ ] 用 HTML5 DOM 解析器（非正则）实现内部 `DocAst`/`DocBlock`（不叫 `eas-doc-v1`，对外序列化仅在 `render/agent.rs` 为 `eas-blocks-v1`）：段落、列表、链接、强调/颜色摘要、内嵌图片（`cid:`/`content_id`/alt/文件名）、表格、`code`、引用标记 `quoted`；剥离 `<style>`/class/`<script>`/注释/隐藏 preheader；不解析外部/内嵌样式表。
- [ ] 表格：`<tr>/<td>/<th>` 建网格；`rowspan`/`colspan` 展开重复填充并在 table block 附 `spans` 源单元格 `{row,col,rowspan,colspan}`（`row`/`col` 0-based，相对剔除表头后的 `rows` 数据网格；仅数据行内 `rowspan>1||colspan>1` 源单元格；表头合并展开进 `headers` 不列 spans；越界截断、非法/0 按 1、>MAX_SPAN 截断并 warning）；上限 `MAX_TABLE_ROWS=2000`/`MAX_TABLE_COLS=200`/`MAX_TABLE_CELLS=100_000`（按展开后网格）/`MAX_SPAN=200`，超限整表降级顺序文本块+warning；嵌套表扁平化进外层单元格文本，`MAX_TABLE_NEST_DEPTH=3`，超深/嵌套表超限按纯文本摊平进父单元格+warning；表头判定优先级 `<thead>` → 首行全 `<th>` → 首行全部 `<b>/<strong>` 或行内 bold 或统一行内背景色，多行 `<thead>` 展开后按列去重非空文本以 `" / "` 连接为单行 `headers`；仅 class/`<style>` 表头样式不参与（预期 `headers=[]`，首行保留 `rows`）。
- [ ] 引用历史识别（`-----原始邮件-----`、`blockquote`、常见客户端引用容器）+ `quoted: true`；解析失败/空 HTML 回退 `html_text::html_to_text`；纯文本生成段落/`code`；共享文本净化清理 C0/C1（保留 `\n`/`\t`）。
- [ ] 单测：CJK、合并单元格（含 spans 0-based 坐标）、大跨度超限、空单元格、嵌套表（含深度超限）、多行 `<thead>`、class 样式表头、实体/畸形 HTML、引用识别、控制字符。

### 12c 读信 Fetch 策略、CLI 模式与兼容矩阵（`service/read.rs`、`cli.rs`、`main.rs`）

任务：
- [ ] 默认 human/`--agent`/`--open`：非 S/MIME 与顶层 detached 签名：`body_html` 缺失/为空或 `html_state != full` 时，即使 `body_text` 非空也 ItemOperations Fetch Type=2；成功后缓存使用；Fetch 的认证/网络/协议错误沿用现有 `read` 行为转 warning 并 exit 0、回退本地可用正文（缓存 HTML/`body_text`）；凭据解析失败但存在本地正文/HTML/S/MIME 时降级 exit 0，否则沿现有认证错误码非零退出。S/MIME 路由按 **CMS 结构与所在 MIME 层级** 判定（`smime.p7m`/`smime.p7s` 仅容器名，不作 detached 判据）：顶层加密（enveloped-data）与顶层 opaque signedData（内含 eContent）走权威内层 MIME（12a），不回退外层 HTML，也不对外层做 Type=2 Fetch；顶层 detached 签名（无内嵌 eContent，可能是 `multipart/signed` 或文件名 smime.p7s 的分离签名）走外层正文并展示验签状态（`verification_failed` 不影响展示）；解密/验签后内层 MIME 的 multipart/signed/opaque signedData 始终按权威内层递归。`--fetch` 在 P12 模式下：非 S/MIME/顶层 detached 强制重取外层 Type=2（detached 重新验签）；顶层加密/opaque signedData 绝不发送外层 Type=2，而是绕过本地 S/MIME 附件缓存（`service/smime.rs` 本地 `local_path` 优先与 `main.rs` 已有附件不走网络的行为在 `--fetch` 下调整），用 ItemOperations 重取对应 p7m/opaque p7s 附件后重新解密/验签；重取/解密失败时若旧附件结果可用则使用旧结果+warning，否则展示 S/MIME 错误/warning 并 exit 0，绝不回退外层缓存正文/HTML。
- [ ] 兼容矩阵：`--html`/`--json`/`--html --json` 保持旧 Fetch 与输出行为；`--agent` 与 `--json`/`--html`/`--open` 互斥；`--open` 与 `--json`/`--html`/`--agent` 互斥；`--allow-remote`/`--print-path` 仅与 `--open` 同用；非法组合退出 2；`--fetch`/`--id`/`-f`/`--latest/--reverse` 合法组合。
- [ ] 模式路由：外层 HTML/顶层 detached 签名/加密或顶层 opaque signedData 权威内层/内层 signed 权威内层/纯文本 → AST 或净化 DOM；S/MIME 解密/验签失败展示 error/warning 且 exit 0；正文 Fetch 错误转 warning exit 0，凭据解析失败有本地内容时降级 exit 0、无本地内容时沿现有认证错误码退出（与 DESIGN §6.1.1 一致）。
- [ ] 离线测试：非空 `body_text`+缺失 HTML 触发 Fetch、HTML-only、截断后 Fetch 成功/失败回退（warning + exit 0）、顶层加密/opaque（含文件名 smime.p7s 的 opaque）权威不回退外层、解密后内层 multipart/signed/opaque 仍为权威内层、顶层 detached（含文件名 smime.p7s 的 detached）走外层 HTML 且 `--fetch` 重取外层并重验签、加密/opaque `--fetch` 不发送外层 Type=2 且绕过本地缓存（本地旧 p7m、服务端新 p7m；附件 Fetch 失败但外层缓存存在时绝不回退外层）、`--html --json` 回归、非法组合、退出码（Fetch 失败转 warning exit 0 / 无本地内容凭据失败非零）。

### 12d 默认 human 终端富文本（`render/text.rs`）

任务：
- [ ] 输出：邮件头（主题/From/To/Cc/时间/S/MIME 状态/附件摘要）→ AST 正文 → 附件与内嵌图片清单；ANSI 样式（粗/斜/下划线/颜色/反显；`NO_COLOR` 禁用全部自身 ANSI）；链接 `文本 (URL)`；引用缩进/分隔；内嵌图片占位 `[内嵌图片: 文件名]`；不联网取图。
- [ ] 所有终端输出在施加自身 ANSI 前经共享控制字符净化（主题、地址、正文、表格单元格、链接、附件名、warning；剥 ESC/CSI/OSC/C0/C1，保留换行/制表符）；`NO_COLOR` 不替代净化；测试 OSC/CSI 注入。
- [ ] 表格 CJK 对齐（`unicode-width`；`terminal_size`/平台 API 取宽度，非 TTY/未知按 100 列）；超宽先压缩/换行，仍超宽降级逐行卡片并提示 `--open`。
- [ ] 纯文本段落/等宽换行；S/MIME 状态/warning；截断/缺 HTML warning；退出码同 DESIGN §6.1.1/§6.1.3；测试含 CJK、宽表、控制字符。

### 12e `--agent` 结构化 JSON（`render/agent.rs`）

任务：
- [ ] `read --agent` 输出 UTF-8 JSON（§6.1.4 schema v1：`schema_version/id/folder/server_id/subject/from/to/cc/date/body{format:"eas-blocks-v1",blocks}/links/attachments/inline_images/smime/warnings/truncated`）；确定排序、无 ANSI/原始 HTML/CSS；错误写 stderr、stdout 不输出半截 JSON。
- [ ] 字段兜底：地址解析失败 `name=null,address=raw`、缺失 `from={"name":null,"address":null}`/数组空；`date` 由 `received_at` 规范化为 RFC3339 UTC 或 null；`smime` 独立投影 `{kind,status,backend,signer:{subject,issuer,email}|null,error,warning}`；附件与 `inline_images` 统一对象 `{id,name,size,inline,content_id,source,index}`（message: `id` 本地 id、`index:null`；smime_inner: `id:null`、`index` 0-based；`inline_images` 仅正文引用项按出现顺序去重）；`schema_version=1` 兼容规则（破坏性变更升版并升级 `body.format`，可选字段/新 block type 可 additive，消费者忽略未知字段/跳过未知 block type）；blocks 含 `spans`、内嵌图不内联 base64、引用 `quoted`；截断/降级/缺 HTML/内嵌图失败/验签失败写 `warnings`。
- [ ] `--agent` 单独即 JSON；与 `--json`/`--html`/`--open` 互斥（退出 2）；保留 `--json`/`--html --json`/`--html` 旧行为不变。
- [ ] 单测：schema 快照（含附件/内嵌图完整字段与未知字段/block 兼容）、地址/时间兜底、S/MIME 投影、表格、引用、截断/warnings、模式互斥、旧 JSON 回归。

### 12f `--open` 本地可视化预览（`render/preview.rs`）

任务：
- [ ] 生成完整本地 HTML 页面：`index.html` 人工头信息栏（主题/From/To/Cc/时间/S/MIME 状态/附件列表与大小/warnings，全部 HTML 转义；受信任外壳：普通 DB 附件一律 fail-closed 不生成链接，唯一例外是 CLI 把三重校验通过的内层光栅附件写入当前预览目录固定安全名 `attachment-<n>.<ext>` 后生成的链接，绝不接受邮件提供的文件名/路径/URL）+ `body.html` 正文区（**净化后的原 HTML DOM**，非 AST；纯文本严格转义 `<pre>`）；外壳用 `<iframe id="mail-body" sandbox="" src="body.html">` 隔离（不启用任何 allow-*：无脚本/同源/弹窗/顶层导航）。
- [ ] DOM allowlist 净化：允许安全结构/排版/表格/链接/图片/style 标签；剥离 `script/iframe/frame/object/embed/form/base/meta/link/svg/math/template/noscript` 等；属性白名单（另允许 `img` 上净化器写入的 `data-eas-remote-src`），剥 `on*`/`srcdoc`/`srcset`/`formaction`/`ping`/`background` 及 `javascript:`/`vbscript:`；原始 HTML 自带 `data:` URL（含 `data:image/*`、`data:text/html`）在净化阶段一律剥离，只保留 `cid:` 占位，后续由 CLI 对魔数校验通过且未超上限的 CID 写回 `data:image/...`；`a href` 仅 http/https/mailto + `rel`；`img src` 仅允许 CLI 重写生成的光栅 `data:image/(png|jpeg|gif|webp)`（或 `--allow-remote` 的 https），禁止任意 `file:`（正文不出现本地文件链接）；`data-eas-remote-src` 仅可出现在 `img`、值 HTML 转义、永不加载；CSS 声明 allowlist 解析（安全属性；拒绝 `@import`/`url()`/`image-set()`/`expression()`/`behavior`，规范化转义/注释，无法解析丢弃）。
- [ ] CSP（外壳与正文分离）：`index.html` 为 `default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; connect-src 'none'; frame-src file:`（仅允许加载同目录 `body.html`）；`body.html` 自带 CSP 为 `default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; connect-src 'none'; frame-src 'none'`（禁止嵌套 frame）；默认远程图片写 `data-eas-remote-src` 占位不加载并在头栏提示数量；`--allow-remote` 仅把 `body.html` 的 `img-src` 改为 `data: https:`（仍禁脚本/外部 CSS/字体/file:）。
- [ ] 内嵌图片：取正文引用 `cid:`（本地 `local_path` 优先，否则幂等 Fetch），普通邮件无 DB MIME，仅依据文件头魔数识别 PNG/JPEG/GIF/WebP 并用验证后的魔数决定 `data:image/...;base64,...` MIME（不写 `file:`，不改变 CSP `img-src data:`）；S/MIME 内层 CID 图片另需魔数与 `InnerPart.mime` 一致；无法识别/SVG/其它类型占位+warning；失败占位+warning；仅 `--open` 实际取图/内嵌时适用上限：`MAX_INLINE_IMAGE_COUNT=100`（按去重后的唯一 CID 数计，重复引用同一 CID 只内嵌一次）、`MAX_INLINE_IMAGE_BYTES=10 MiB`（单张解码后原始图片字节）、`MAX_INLINE_IMAGE_TOTAL_BYTES=50 MiB`（去重后原始图片字节累计，不是 base64 编码后的 `body.html` 大小）；按正文首次出现顺序处理；元数据估算超限时不 Fetch/不内嵌，元数据缺失或被低估时允许先 Fetch 再按实际字节拒绝内嵌；超限位置占位+头栏 warning。普通（非内嵌）附件只列清单并提示 `eas-cli download --id <message_id> <attach-id>`；因 DB/`Attachment` 无 MIME 字段且 P12 不改 schema，普通（非内嵌）附件一律 fail-closed：即使本地已缓存也不生成 `a href`，只保留原缓存路径，不复制为 `.bin`。S/MIME 内层附件有 `InnerPart.mime`：仅当 `InnerPart.mime`、规范化扩展名与文件魔数三者一致且属于 `PREVIEW_OPENABLE_EXTS={png,jpg,jpeg,gif,webp}` 光栅类型时写入 `attachment-<n>.<ext>` 并允许头栏链接；否则写入 `attachment-<n>.bin` 且不生成 `a href`，只显示文件名/大小/预览目录位置；HTML/XHTML/SVG/XML/JS/宏文档/PDF 等主动内容一律不可点击。
- [ ] 预览文件与生命周期：根 `<数据目录>/preview/<account_hash>/`；最终 `<message_id>-<server_id_hash>/`；临时 `.tmp-<key>-<pid>-<nonce>/`；备份 `.old-<key>-<nonce>/`；锁 `<数据目录>/preview/<account_hash>/.locks/<key>.lock`（持久零字节文件，启动清理不删除，避免 unlink/recreate 竞态）；最终目录含 `.eas-cli-preview.json` marker（version/tool/account_hash/folder_id/message_id/server_id/server_id_hash/created_at）、`index.html`、`body.html`、内层附件安全文件（marker 最后写入并校验匹配目录名）。Unix 0700/0600、Windows `secure_fs` 受保护 DACL、拒绝 symlink/junction/reparse。替换协议：最终目录存在则先 rename 为 `.old-*` → rename 临时目录为最终 → 删 `.old-*`；第二步失败还原 `.old-*` 并删临时目录；`.old-*` 恢复前校验 marker 的 tool/account_hash/message_id/server_id_hash 与目录名及父 account_hash 一致，无效 marker 不恢复不删除。锁用 OS 级排他文件锁（Rust std `File::try_lock`，flock/LockFileEx，崩溃自动释放，无陈旧锁/owner token TOCTOU）；获取失败 100ms 轮询最多 `PREVIEW_LOCK_TIMEOUT_SECS=30` 后 exit 1；建临时目录、替换、回滚及启动清理条目均须持对应 key 锁；启动清理对候选先 `try_lock`，拿不到跳过；取得对应 key 排他锁后在锁内复核并删除 `.tmp-*`，`.old-*` 在最终缺失且 marker 一致时恢复、最终存在且 marker 一致时删除，无法占锁/marker 无效跳过；`PREVIEW_RETENTION_DAYS=7` 仅持锁清理 marker 校验通过且超期的最终目录；不写解密明文/预览内容入 SQLite。
- [ ] 浏览器启动：macOS `open`；Windows `ShellExecuteW`（`Win32_UI_Shell`）；Linux 尝试 `xdg-open`（best-effort，不在 P12 验收范围）；失败输出 `preview: <index.html 的绝对路径>` + warning exit 0，成功输出 `opened: <index.html 的绝对路径>`；`--open --print-path` 不启动浏览器、stdout 仅输出一行 `index.html` 的绝对路径；launcher 可注入以便离线测试。
- [ ] 退出码/降级：无 HTML 纯文本生成 `<pre>`；S/MIME 解密/验签失败沿用 read 行为（错误/warning，exit 0）；单图失败占位+warning 不阻断；正文 Fetch 的认证/网络/协议错误沿用现有 read 行为转 warning 并 exit 0（按可用本地正文生成页面）；凭据解析失败但存在本地正文/HTML/S/MIME 时降级 exit 0，否则沿现有认证错误码非零退出；`--open` 与 `--agent`/`--html`/`--json` 互斥，`--allow-remote`/`--print-path` 仅配 `--open`。
- [ ] 测试：XSS/`<base>`/`<meta refresh>`/svg/math/CSS URL/file: 路径/远程拦截、`--allow-remote` HTTPS、原始 HTML 自带 `data:image/*`/`data:text/html` 被剥离、`data-eas-remote-src` 仅出现在 `img` 且 HTML 转义、CID 内嵌图片数量/单图/总量超限时占位+warning、头栏转义与附件打开白名单（普通（非内嵌）附件即使已缓存也无 `a href` 且不复制 `.bin`；内层伪装 `.txt` 实为 HTML、扩展名/`InnerPart.mime`/魔数不一致、PDF/SVG/JS/宏文档及主动内容附件均无 `a href` 且落盘 `.bin`；三者一致的光栅内层附件可点击；普通 CID 按魔数识别、内层 CID 魔数与 MIME 不一致占位 warning）、外壳/正文 CSP 静态断言（body 显示、嵌套 iframe/脚本被阻止）、marker/持锁清理/崩溃残留 `.tmp`/活动锁跳过/并发锁等待与超时/`.old` marker 校验回滚/替换失败/symlink-junction、纯文本、内层 HTML/CID/附件、模式互斥、launcher/print-path（断言输出 index.html 绝对路径）。

### 12g 文档与验收

- 协调者在代码集成后更新 README / `skills/eas-cli/*` / CHANGELOG：`read` 默认输出变更、`--agent` schema v1、`--open`/`--allow-remote`/`--print-path`、模式兼容矩阵（含 `--html --json` 保持旧语义）、Fetch 策略、S/MIME 内层附件获取方式、预览目录生命周期；开发 worker 不改文档。
- 离线验收（开发 worker）：`cargo fmt --all -- --check`、`cargo build --offline --locked`、`cargo test --offline --locked`、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿；测试不联网、不用真实凭据/真实邮件，夹具脱敏/合成。
- 真实环境验收（主控，联网，抽样）：普通 HTML 邮件（含表格/内嵌图）、纯 HTML-only、纯文本通知、S/MIME 加密（含 HTML/内嵌图/普通附件）与签名邮件各至少 1 封，核对：
  - 默认 `read` 终端富文本可读、CJK 表格对齐、内嵌图占位、S/MIME 状态/退出码正确；非空 `body_text` 但缺 HTML 的邮件能触发 Fetch；
  - `read --agent` JSON 可解析、表格 `headers/rows/spans` 与 Webmail 一致、无原始 HTML/CSS 噪声、字段兜底/`warnings`/`smime` 投影正确；
  - `read --open` 在 macOS Safari/Chrome 与 Windows Edge 浏览器页面显示头信息栏/附件/内嵌图片/正文排版，正文 iframe 正常显示且嵌套 iframe/脚本被阻止；默认阻止远程资源并提示，`--allow-remote` 仅 HTTPS 图片生效，`--print-path` 输出 `index.html` 的绝对路径，预览目录清理/diff 无残留；
  - `read --html`、`read --json`、`read --html --json` 旧行为不回归；
  - 清理预览目录/临时附件，确认无真实邮件内容/凭据入库；
  - Windows 真机（交互式桌面会话）核验 `--open` `ShellExecuteW` 启动、预览目录 ACL/marker 清理、`--open --print-path`（输出 `index.html` 绝对路径）；Linux 仅 best-effort 不作验收门槛。
- 独立审查（新 review worker，Codex）审查 P12 提交；按 findings 裁决修复后复审。

**验收记录**：待补。

---

## 不确定点 / 需要验证的清单（按优先级）

1. **HTML-only 邮件正文**（P3）——决定读信是否残废，最优先确认
2. **SaveInSentItems 是否生效**（P5）——决定已发送副本
3. ~~**Sync Change/Delete 语义**（P6）~~ 已验证（2026-12-22）：读状态/删除走 Sync Commands（响应在 `Responses`），移动走 MoveItems（Status=3 成功）；详见 `docs/eas-notes.md`
4. ~~**S/MIME `security cms` 解密**（P8）~~ 已验证（2026-12-22）：正常 HOME + 钥匙串授权下 `read` 成功解密真实 `smime.p7m`（含 signed-inner 验签），另修复 warning 重复 bug；详见 8a 验收记录
5. ~~**发信签名+加密的互操作**（P8b）~~ 已用真实公司 pfx 经 eas-cli `send --sign --encrypt` 自发自收实测通过（2026-12-22，`decrypted_and_verified` + CA 链校验；测试信已删）；Apple Mail/对方客户端实际打开确认未单独执行
6. ~~**草稿 Sync Add/Change/Delete 与发送草稿**（P11a）~~ 已验证（2026-12-23）：草稿创建必须 `AirSyncBase.Body{Type=4, Data=<完整 MIME>}`（字段式被忽略）；Sync Change 对草稿内容无效（仅 Read 生效），编辑改为替换式 Add+Delete；Drafts 必须 `FilterType=0`；附件/HTML/长正文/Bcc/SendMail 流程均已实测；详见 `docs/eas-notes.md`「P11a 草稿实测」
7. **读信展示格式与 HTML 承载**（P12）——已抽样（2026-12-23）确认 HTML 为主、内嵌图片多（附件 46.3%）、约 48.5% 为 S/MIME 加密；待实现验证：S/MIME 内层 MIME 的 HTML/内嵌图提取、复杂合并单元格表格还原、终端 CJK 表格宽度降级、`--open` allowlist 净化/CSP/远程资源拦截、预览目录 marker/清理、Windows `ShellExecuteW` 启动与 `--print-path`（Linux best-effort，不作验收门槛）
8. 以上每项验证完，结果补进 `DESIGN.md` §2 或 `docs/eas-notes.md`
