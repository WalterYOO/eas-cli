---
name: eas-cli
description: >-
  Operate eas-cli, the macOS command-line email client for a company EAS 12.0
  mailbox: check account, list folders, sync mail into local SQLite, list,
  search, read (including HTML and S/MIME decrypt/verify), inspect metadata,
  list/download attachments, send mail (plain/HTML/attachments, S/MIME
  sign/encrypt), mark read/unread, move, delete, watch for new mail via
  long-polling, and query/cache recipient S/MIME certificates. Use when the
  user mentions eas-cli, EAS 邮箱, 公司邮箱, 工作邮箱, 同步邮箱/同步公司邮箱, 收件箱,
  读邮件, 发邮件, 搜索邮件, 查看文件夹, 附件/下载附件, 标记已读/未读, 移动邮件,
  删除邮件, 监听新邮件/watch, S/MIME 加密或签名邮件, 证书/certs, or asks to
  access a company mailbox from the command line.
---

# eas-cli

`eas-cli` 是 macOS 上通过 EAS 12.0 访问邮箱的命令行客户端。邮件缓存在本地 SQLite：
读/搜大多离线，发信、同步和状态变更联网；不要凭想象拼参数，先看本文件与对应 reference。

## 先读哪个文件

- 本文件：判断流程、选择命令、安全确认边界。
- `references/commands.md`：每个子命令的完整参数、默认值、输出/JSON 字段、离线/联网行为（需要精确参数或解析 JSON 时读）。
- `references/smime.md`：`certs`、S/MIME 解密/验签、`--sign/--encrypt`、pfx/钥匙串与证书校验（涉及时读）。
- `references/troubleshooting.md`：错误信息、退出码、已知限制与踩坑（失败或行为异常时读）。

## 调用前检查

1. 找二进制：`command -v eas-cli`；仓库内用 `./target/release/eas-cli`（不存在先
   `cargo build --release --offline --locked`）。用 `eas-cli --version` 或
   `eas-cli --json version`（输出 `{"name","version"}`）确认可用。
2. 确认账号（离线）：`eas-cli whoami`（或 `--json`）。默认配置
   `~/.config/eas-cli/config.toml`（权限 0600），可用全局 `--config PATH` 覆盖。
3. 默认数据路径（均跟随 `HOME`）：数据库 `~/Library/Application Support/eas-cli/eas.db`；
   附件目录 `~/Library/Application Support/eas-cli/attachments`。
4. 演练隔离：`HOME=/tmp/eas-cli-sandbox eas-cli --config /tmp/eas-cli-sandbox/config.toml ...`，
   不要在隔离演练中访问真实 Keychain / 真实邮箱。全局选项：`--config PATH`、`--json`、
   `-q/--quiet`（只影响 `sync`/`watch` 的 human 输出；`--json` 仍输出，错误/警告仍写 stderr）。

## 核心模型

- **先 `sync` 再本地读**：`list`/`search`/`show`/`attachments` 只读本地库；未同步过会报
  `no local mailbox data ... run eas-cli sync first`。
- **文件夹**：默认收件箱按文件夹类型 type=2 解析（`1` 只是常见 server_id 示例，不保证固定）；
  默认不带 `-f` 即是收件箱，不要硬编码 `-f 1`。`-f/--folder` 接受显示名（如 `收件箱`、
  `垃圾邮件`）、实际 server_id（以 `folders`/本地库为准）或类型名（`inbox`/`收件箱` 无同名
  文件夹时映射到 type=2）。`sync` 每次先 FolderSync 刷新本地表；`watch` 校验监听目标只用已有
  本地表，检测到变化进入同步时才刷新；`folders` 只查询服务器，不写本地表。
- **顺序序号 seq**：文件夹内按 `received_at DESC, id DESC` 排名，`1` = 最新。`read`、`show`、
  `attachments`、`download`、`mark`、`move`、`delete`、`smime show` 的位置参数默认按 seq 解析；
  `list` 没有目标位置参数（`list 1` 是用法错误，退出 2），只展示 seq 列（`--id` 增加本地 id 列）。
  seq 随同步、状态变化、移动、删除而漂移——**不要跨操作缓存 seq**；脚本化优先用 `--id`
  （本地数字 message id，或 ServerId 唯一前缀），或在同一时刻解析并操作。
- **`--id`（注意跨账号）**：同一 `HOME` 下所有账号共用同一个 SQLite 数据库，`--config` 只切换配置、
  不隔离 DB。`--id` 的本地数字 id / ServerId 前缀在**全库跨账号**解析，且忽略 `-f`（纯数字先按
  本地 message id，否则按 ServerId 唯一前缀；不唯一会报错并列出候选）。使用前先用当前账号的
  `list --json` / `search --json` / `show --json` 确认目标归属当前账号；**不要**拿来源不明的缓存
  id 直接做 `mark`/`move`/`delete`/`download` 等变更或下载；必要时先核对 `whoami` 与目标邮件所在
  文件夹/账号。
- **`--latest`**：`read --latest` / `show --latest` 取当前文件夹最新一封（seq 1）；
  `--latest --reverse` 取最旧一封（最大 seq）；不能与位置参数或 `--id` 同用。
- `list --reverse` 只反转展示顺序（旧→新），每行 seq 仍按由新到旧计算。
  `show <seq>` 查看 id/server_id 等元信息（不输出正文、不 Fetch、不联网）。

## 在线 vs 离线

| 类型 | 命令 | 说明 |
| --- | --- | --- |
| 仅本地 | `whoami` `version` `list` `search` `show` `attachments` | 无网络请求；后四者需已 `sync` |
| 联网 | `login` `folders` `sync` `download` `send`（非 dry-run）`mark` `move` `delete` | 需配置账号 + 凭据（Keychain 或 `EAS_PASSWORD`） |
| 混合 | `read` `smime show` `watch` `certs` | 见下 |

- `read` 有两条**独立**的联网/凭据路径，不能仅凭 `body_state=full`/`html_state=full` 断定完全离线：
  1. 正文/HTML Fetch：纯文本已完整（`body_state=full` 且非空）且未加 `--fetch` 时不触发；否则
     ItemOperations Fetch 全文（纯文本仍缺失/为空时再 Fetch HTML 并转可读文本）。S/MIME 加密邮件
     的自动正文 Fetch 会跳过（`--fetch` 除外）。`--html`：`html_state=full` 且未 `--fetch` 时
     不触发；否则 Fetch HTML（`BodyPreference Type=2`）；`--html --fetch` 同时刷新纯文本与 HTML。
  2. S/MIME 附件：检测到 `smime.p7m`/`smime.p7s` 后，若该附件本地 `local_path` 可读则纯本地解密/
     验签；否则即使正文/HTML 已完整缓存，也会解析凭据并尝试 ItemOperations Fetch 附件（独立
     于路径 1）。凭据解析失败或 Fetch 失败不使命令失败：结果降级为 `smime.status=unverified`
     并带 `smime.error`，退出 0。
  - 正文/HTML Fetch 失败或凭据 Auth 失败但本地已有内容时，只打 warning 并展示本地内容（退出 0）。
  - 要严格离线/不取凭据：用 `show`/`list`/`search`/`attachments`；要用 `read` 纯本地，需确认
    正文/HTML 与 S/MIME 附件都已本地缓存（否则接受降级或可能触发 Fetch）。
- `smime show`：先解析消息并按需 Fetch 正文；S/MIME 附件本地 `local_path` 可读时不联网，否则
  解析凭据并 Fetch（失败同样降级、退出 0）。`read` 检测到 S/MIME 时也会自动走该管线。
- `watch`：先在本地校验心跳、配置和目标文件夹（需已有本地库），再取凭据联网。
- `certs`：始终解析凭据并构造 Transport；缓存全部命中时不实际发 GAL 请求；未命中或
  `--refresh` 会查 GAL。
- `send --dry-run`：不联网、不取密码、不读 pfx/证书，但仍需已配置账号（读取 config 与正文/附件
  文件并构造 MIME）。

## 常用配方

### 同步与文件夹

```bash
eas-cli folders                                # 服务器文件夹 + 本地 total/unread
eas-cli sync                                   # 默认收件箱，增量同步
eas-cli sync -f 垃圾邮件
eas-cli sync --all                             # 所有邮件类型文件夹
eas-cli sync --json                            # 结构化结果，含 elapsed_ms
eas-cli sync --quiet --json                    # 无进度/人类输出，仍输出 JSON
```

默认只同步 3 个月内邮件（配置文件 `[sync]` 可调 `filter_type=6`、`window_size=25`、
`max_pages=40`）。`-f` 与 `--all` 互斥（用法错误退出 2）。

### 列表、搜索、读信

```bash
eas-cli list -f 收件箱 -n 10
eas-cli list --unread --json
eas-cli list --reverse --id
eas-cli search "关键字" -f 收件箱 --unread -n 10 --json
eas-cli read 1                                 # 收件箱最新一封
eas-cli read 1 --json
eas-cli read --latest --reverse -f 收件箱      # 最旧一封
eas-cli read 1 --html                          # 原始 HTML 正文
eas-cli read --id 62 --json                    # 按本地 id / ServerId 前缀
eas-cli show 1 --json                          # 元信息（无正文、不联网）
```

- `list` 默认收件箱、`-n/--limit` 默认 20、`--search TEXT` 本地过滤 subject/from/body。
- `search` 关键词不能为空（纯空白由 clap 拒绝，退出 2）；匹配 subject/from/body，默认跨全部本地
  文件夹（ASCII 大小写不敏感）；`-n` 默认 20。
- `read` 人类输出含 `ID (ServerId)` 头与正文；`--html` 输出原始 HTML（纯图片 HTML 转文本可能为
  空，此时用 `--html`）。

### 附件

```bash
eas-cli attachments 1 --json                 # 先查看附件 id / file_reference
eas-cli attachments --id 62 --json
eas-cli download 1 17                        # 17 = 上面输出里的附件 id
eas-cli download 1 17 -o /tmp/file.bin --json
```

- 第二个参数是附件本地 id 或 `file_reference`（精确/唯一前缀；可用 `attachments` 查看）。
  示例里的 `17` 只是附件 id 形态；不要直接输入 `<...>` 占位（shell 会当作重定向），
  `file_reference` 前缀如含 shell 元字符要加引号。
- 默认保存到 `attachments/<safe_server_id>/<safe_display_name>`；重名（或清洗后同名）自动
  `-2`/`-3`；重下同一附件复用其 `local_path`。`-o` 自动创建父目录，拒绝 `..`、空路径、尾部 `/`、
  非 UTF-8 路径。Fetch/解析/路径校验失败不落盘、不改 DB；成功取回字节后先落盘（临时文件 +
  rename）再更新 DB。**覆盖风险**：`-o` 目标已存在时会被覆盖（若随后 DB 更新失败文件仍保留新
  内容；仅本次新建的文件会被清理）；默认目录重下同一附件复用 `local_path` 时也会写回该文件。
  使用 `-o` 前确认目标不存在或已获用户覆盖授权；大小与元数据不一致只给 warning。

### 发信

```bash
eas-cli send --to bob@example.com --subject "主题" --body "正文" --dry-run
eas-cli send --to bob@example.com,carol@example.com --cc dave@example.com \
  --subject "周报" --body-file report.txt --attach report.pdf --dry-run
eas-cli send --to bob@example.com --subject "HTML" --body "<b>hi</b>" --html
printf 'body\n' | eas-cli send --to bob@example.com --subject "stdin" --body-file -
```

- 必须 `--subject` + (`--body` 或 `--body-file`，二选一)；收件人至少一个（`--to/--cc/--bcc`
  可重复或用逗号分隔）；地址须为 `local@domain`，不能含空白/控制字符/`<>,`。
- `--body-file -` 读 stdin，不能与 `--pfx-password-stdin` 同用。
- Bcc 地址写入提交给服务器的 raw MIME `Bcc` 头供路由；**成功输出（human/JSON）与 `--dry-run`
  摘要**只显示数量（`bcc_count` / `Bcc: (N recipients)`），不展示地址；S/MIME 内层 payload 不含
  Bcc 头。**但错误路径可能泄露**：`send` 在收件人证书查找/校验失败等错误 stderr 中可能包含
  Bcc 地址（或收件人地址/校验原因）。不要把失败命令的原始 stderr 直接转发或贴到共享位置，先
  脱敏；向用户汇报时避免复述 Bcc 地址。
- 真实发送前先 `--dry-run` 核对。真实发送非幂等、不自动重试；`--no-save-sent` 省略
  `SaveInSentItems=1`（本服务器上该参数不生效）。
- S/MIME：`--sign`、`--encrypt` 或两者同用（sign-then-encrypt）；`[smime] default_mode` 仅在未给
  这两个 flag 时生效。详见 `references/smime.md`。

### 状态变更（本地校验 → 联网 → 本地更新；失败/不确定时先 sync 核对）

```bash
eas-cli mark 1 --read
eas-cli mark 1 --unread
eas-cli move 1 垃圾邮件
eas-cli delete 1
eas-cli delete 1 --permanent
```

- 失败/结果不确定时本地状态分三类：
  1. 请求前校验失败 / 服务器明确拒绝（Status 或响应校验不通过）：本地邮件状态与 SyncKey 不变。
  2. 网络错误/超时/响应异常（结果不确定）：服务器状态未知；`mark`/`move`/`delete` 均非幂等且不自动重试，
     **不要盲目重试**；先 `sync` 或重新 `list`/`show` 确认。
  3. 服务器成功但本地 DB 更新失败：命令可能退出 1，但服务器已变更；`mark`/`delete` 先保存响应
     SyncKey 再更新消息，SyncKey 可能已推进而 `read`/本地行未更新；`move` 可能服务器已移动但本地
     未 relocate。先 `sync`/核对，不要直接重复变更。
- `mark` 必须二选一 `--read`/`--unread`；`mark`/`delete` 需要本地 SyncKey（先 `sync`）。
- `move` 目标必须是本地已知邮件文件夹（先 `sync` 刷新文件夹表）、邮件类且不能是当前文件夹；成功后
  本地原地 relocate（保留正文/附件/`local_path`）。服务器不下发 Sync 变更事件（已知限制）。
- `delete` 默认移入已删除（`DeletesAsMoves=1`）；`--permanent` 永久删除、不可恢复。

### 监听新邮件（`watch`）

```bash
eas-cli watch                                  # 监听收件箱，心跳 60s
eas-cli watch -f 收件箱 -f 垃圾邮件
eas-cli watch --all --heartbeat 120
eas-cli watch --once --json                    # 只跑一轮，NDJSON
```

- 心跳范围 `60..=8000`，默认 60；`-f` 可重复、与 `--all` 互斥；先确保已 `sync`（需本地库和文件夹）。
  启动校验/解析监听目标只用已有本地表；只有 Ping 有变化并进入增量同步时才 FolderSync 刷新本地
  文件夹表。
- 长轮询 Ping；有变化时对变化文件夹分别执行增量 `sync`。`--json` 是 NDJSON：stdout 每行一个对象
  （`started` / `sync` / `no_changes`），立即 flush；警告与进度写 stderr。`started` 在首次 Ping
  之前输出，因此首次 Ping 失败（如网络错误退出 4）时 stdout 可能已有 `started`；脚本必须同时检查
  退出码和已输出事件。
- 建议在 tmux / 后台 / 独立终端运行；Ctrl-C 结束（退出码 130）。
- 限制：Ping 使用非幂等请求，HTTP 5xx 直接失败（退出码 5，不无限重试）；仅 `Error::Network`
  指数退避（2s→30s，`--once` 不重试）；未监听的变更 folder id 只警告一次并忽略。

### 证书

```bash
eas-cli certs bob@example.com --json
eas-cli certs alice@example.com bob@example.com --refresh
```

默认缓存优先，未命中查 GAL 并写缓存；`--refresh` 强制重查。有缺失证书时先打印结果（`--json`
也会输出数组），再以退出码 1 报错（stderr 列出原因）。详见 `references/smime.md`。

## 输出与退出码

- 默认 human 输出；`--json` 输出 pretty JSON 到 stdout（`watch --json` 例外：NDJSON 单行）。
- 错误与输出通道的规则与例外：
  - 常规错误写 stderr，格式 `eas-cli: <category>: ...`；clap 用法错误（退出 2）格式是
    `error: ...` + Usage。
  - stderr 不只错误：进度、提示、警告也写 stderr（如 `read` 的 `eas-cli: warning: ...`、
    `watch` 进度/`warning:`、`sync` 进度）。
  - 出错时 stdout 通常为空，例外：`certs` 缺失证书会先输出结果（含完整 JSON）再 stderr 报错
    （退出 1）；流式 `watch --json` 先输出 `started` 后再失败（如首次 Ping 网络错误退出 4），
    脚本必须同时检查退出码和已输出事件。
  - human 模式 `sync` 的摘要与 `max_pages` 警告写 stdout（`--quiet` 会一并抑制；`--json` 看
    `hit_max_pages` 字段）。
- 退出码：
  - `0` 成功。
  - `1` 一般/配置/输入/数据库错误（未登录、非法 target、缺本地数据、语义校验失败如 heartbeat 越界、无收件人）。
  - `2` 用法错误（clap：未知子命令、缺必填参数、冲突参数如 `-f`+`--all`、空 search query）。
  - `3` 认证失败（Keychain 无凭据、HTTP 401/403）。
  - `4` 网络错误（连接失败/超时耗尽）。
  - `5` 协议/服务器 Status/WBXML 错误（含 HTTP 5xx、3xx 重定向、Sync/ItemOperations Status 非成功）。
  - `130`/`143` 被 SIGINT/SIGTERM 中断。
- JSON 形状速查（字段细节见 `references/commands.md`）：`list` = `[{seq, ...message}]`；
  `search` = `[{...message, folder_server_id, folder_name}]`；`show` = 对象；`read` = message 字段 +
  额外 HTML/fetch/smime 字段；`attachments` = `[attachment]`；`download` = 对象；`sync` =
  `{folders, elapsed_ms}`；`folders` = `[folder row]`；`send` = `{sent, dry_run, ...}`；
  `mark`/`move`/`delete` = 对象；`certs` = `[{email, ..., error?}]`；`smime show` =
  `{message, smime, fetched, fetch_warning}`。
- 脚本使用建议：检查退出码，解析 `--json`，不要解析 human 表格；不要把 stderr 当成功数据。

## 安全与确认边界

- **凭据**：优先已配置的 Keychain（service `eas-cli`，account 为邮箱）；非交互登录用
  `eas-cli login --email you@example.com --server mail.example.com --password-stdin`
  （密码只从 stdin 第一行读）。`EAS_PASSWORD` 仅临时覆盖，供脚本/测试。**不要由你**把密码写进
  命令行参数、日志、文件、提交或回复；不读取用户的密码库/密码笔记；不自行打开或导出
  `.pfx`/`.p12`/私钥文件。pfx 密码只经 `[smime] pfx_password_env` 指定的环境变量（默认
  `EAS_PFX_PASSWORD`）或 `--pfx-password-stdin` 传给子进程；不要在命令行内联设置
  `EAS_PFX_PASSWORD` 等变量为值（会覆盖已有环境变量并进入 shell 历史），预先在环境中设置或走
  stdin。实现限制：`login` 写 Keychain 时调用系统 `security`，密码会作为该子进程参数短暂出现。
- **外发/破坏性操作**：真实 `send`、`delete --permanent`、批量 `move`/`delete`/`mark` 前先向用户
  确认（除非用户已明确要求）；发信前先用 `--dry-run` 核对。`delete` 默认进已删除，`--permanent`
  不可恢复。
- **输入校验**：`--server` 必须是裸主机名（不带 `https://`、端口或路径）；`--email` 必须为
  `local@domain`；非法输入在联网前报错（退出码 1）。
- **隐私**：不要把真实邮箱内容、地址、凭据写进仓库或临时文件；演练用隔离 `HOME`/`--config` 和
  合成数据。不要把解密后的私密邮件内容或凭据写入日志、提交或共享位置（除非用户明确要求并知情）。
- **失败 stderr 脱敏**：`send` 在收件人证书查找/校验失败等错误 stderr 中可能包含 Bcc/收件人
  地址；不要把原始 stderr 直接转发或贴到共享位置，先脱敏；向用户汇报时避免复述 Bcc 地址。

## 已知限制/易错点（详见 `references/troubleshooting.md`）

- `SaveInSentItems=1` 在本服务器不生效：发出的信不会自动出现在「已发送」。
- `move` 后服务器不下发 Sync 变更事件，本地即时 relocate；其他客户端/全量同步前可能不一致。
- 签名邮件 `smime.p7s`（detached）因 EAS `Body` 不是原始签名 MIME，验签可能返回
  `verification_failed`（不会冒充 valid）。
- `security cms` 走登录钥匙串可能弹授权框（锁屏/无人值守会等待）；自动化建议 `[smime] pfx_path` +
  预先在环境中设置密码（不要在命令行内联赋值）。
- `certs` 全缓存命中仍需要配置/凭据与 Transport 构造（虽不发请求）。
- `watch` 的 Ping HTTP 5xx 不重试直接失败；只有网络错误才退避重试。
- HTML 转文本对纯图片/无文字 HTML 可能为空，用 `read --html` 看原始 HTML。
- 数据库 schema v1→v2 自动迁移（新增 `body_html`/`html_state`，旧数据保留）。
- **`--id` 跨账号**：同一 `HOME` 共享 DB，`--config` 不隔离；`--id` 全库解析且忽略 `-f`。先用
  当前账号 `list`/`search`/`show` 确认归属；不要拿来源不明的缓存 id 直接变更/下载。
- **S/MIME 证书错误可能泄露 Bcc**：`send` 证书查找/校验失败等错误 stderr 可能含 Bcc/收件人
  地址；原始 stderr 先脱敏，不要直接转发/贴出。
- **`read` 的离线条件**：正文/HTML Fetch 与 S/MIME 附件 Fetch 独立；缺本地可读 `smime.p7m`/
  `p7s` 时即使正文/HTML 已 `full` 仍可能解析凭据并 Fetch（失败降级 `unverified`、退出 0）；
  严格离线用 `show`/`list`/`search`/`attachments`。
- **默认收件箱不固定 server_id**：省略 `-f` 按 type=2 解析（`1` 只是常见示例）；不要硬编码
  `-f 1`。
- 常见错误：未登录/配置缺失（退出 1，先 `login`）；认证失败（退出 3）；本地无缓存（先 `sync`）；
  `mark`/`delete` 缺本地 SyncKey（先 `sync`）；seq 漂移（改用 `--id` 或重新 `list`/`show`）；
  seq 越界是 `configuration error`（退出 1）；用法错误（退出 2，看 `--help`）。
