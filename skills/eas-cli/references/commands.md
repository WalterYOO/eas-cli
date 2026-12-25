# eas-cli 命令与输出参考

以源码（版本 0.2.0）为准。所有命令通用参数：`--config <PATH>`、`--json`、`-q/--quiet`。
**平台支持**：官方完整支持 macOS / Windows；Linux 仅有限路径可用（设置 `EAS_PASSWORD`，S/MIME 需显式
`[smime] pfx_path` + OpenSSL；无可用系统凭据库，未配置 pfx 时不能使用 macOS 登录钥匙串/`security cms`）。
`--quiet` 目前只在 `sync` 与 `watch` 中生效（抑制 human 输出；`--json` 仍输出；stderr 的错误/警告
仍输出，但 human `sync` 写在 stdout 的 `max_pages` 警告会被一并抑制）。

## 配置与本地数据

- 配置文件默认：macOS/Linux（Linux 仅有限支持）`~/.config/eas-cli/config.toml`；Windows `%APPDATA%\eas-cli\config.toml`
  （canonical，并兼容 `%USERPROFILE%\.config\eas-cli\config.toml`）。`--config PATH` 始终优先；
  Windows 两处配置同时存在时使用 canonical，并在 stderr 警告忽略 legacy。Unix 保存权限 0600；
  Windows 没有 POSIX mode，依赖当前用户 profile 的 ACL。结构：
  ```toml
  [account]
  email = "alice@example.com"
  server = "mail.example.com"      # 裸主机名，不带 scheme/端口/路径
  device_id = "eascli-12345678"    # 1..=32 位 ASCII 字母数字/连字符
  device_type = "eascli"

  [sync]                            # 可选；以下为默认值
  filter_type = 6                   # 6 = 最近 3 个月
  window_size = 25
  max_pages = 40

  [smime]                           # 可选；整段缺失用默认值
  pfx_path = "/path/to/identity.pfx"
  pfx_password_env = "EAS_PFX_PASSWORD"
  ca_file = "/path/to/chain.pem"
  default_mode = "plain"            # plain | sign | encrypt | sign_encrypt
  cert_thumbprint = "AA:BB:CC:..."  # 可选；Windows 原生证书库身份消歧（SHA-1）
  ```
- 数据目录：macOS `~/Library/Application Support/eas-cli`；Windows `%LOCALAPPDATA%\eas-cli`（其他 Unix，
  含 Linux 等仅有限支持平台，为 `dirs::data_dir()/eas-cli`；Linux 下 `dirs` 可能读取继承的
  `XDG_DATA_HOME`，未设置时随 `HOME` 到 `~/.local/share`）。`eas.db`（表：`account`、`folder`、
  `sync_state`、`message`、`attachment`、`cert_cache`）与按需创建的 `attachments`、`eml`、`preview`
  子目录均在该目录下。Windows 可能需要
  `LOCALAPPDATA`（数据目录）以及 `APPDATA`/`USERPROFILE`（配置路径）；非 Windows 配置目录只依赖
  `HOME`（`~/.config/...`，无需 `XDG_CONFIG_HOME`）；隔离演练用临时 `HOME`/`--config`，Linux 还需把
  `XDG_DATA_HOME` 指向临时目录或显式 unset，避免打开宿主机真实 `eas.db`。本地命令打开 DB 时可能
  创建父目录/数据库并初始化或迁移 schema；当前 schema v4：v1→v2 新增 `body_html`/`html_state`，
  v2→v3 新增 `body_is_html`，v3→v4 新增 4 个可空线程头缓存列（`internet_message_id` /
  `in_reply_to` / `references_header` / `reply_to_addr`），旧数据保留。
- 密码来源：环境变量 `EAS_PASSWORD` 非空时优先；否则读平台凭据库：
  - macOS：原生 Security framework 通用密码项（service `eas-cli`，account 邮箱），密码不进入
    argv/外部 `security` CLI，支持长 UTF-8、换行与更新语义；
  - Windows：Credential Manager 通用凭据（TargetName `eas-cli:<email>`，用户名邮箱，按 UTF-16LE
    blob 保存）；
  - Linux / 其他非 Windows 非 macOS：无可用系统凭据库（仅占位：读取固定失败、写入报
    `Keychain backend is only available on macOS; set EAS_PASSWORD or use Windows Credential Manager`），
    必须使用 `EAS_PASSWORD`；
  - 错误文案中的凭据库名称：非 Windows 为 `Keychain`（含 Linux 占位后端），Windows 为
    `Windows Credential Manager`。
  `security cms` 只用于 macOS 未配置 pfx 时的 S/MIME 收信（Linux 没有该命令，未配置 pfx 时会
  尝试 `security cms` 并失败，需显式配置 `[smime] pfx_path` + OpenSSL），不是登录凭据存储。
- **账号与 DB 共用**：同一数据目录下所有账号共用同一个 `eas.db`；`--config PATH` 只切换配置/账号，
  不隔离 DB。`--id`（本地数字 message id 优先，否则当前账号内 ServerId 唯一前缀）在**当前账号范围**
  解析且忽略 `-f`；其他账号的消息视为未找到。使用前用当前账号的 `list --json`/`search --json`/
  `show --json` 核对归属；不要拿来源不明的缓存 id 直接做 `mark`/`move`/`delete`/`download`；必要时
  先核对 `whoami`。
- **默认文件夹解析**：省略 `-f` 时按文件夹类型 type=2 解析收件箱（不硬编码 server_id；`1` 只是
  常见示例值，不保证固定）。`-f` 接受显示名、实际 server_id（以 `folders`/本地库为准）或类型名；
  `inbox`/`收件箱` 在无同名文件夹时映射到 type=2。不要硬编码 `-f 1` 当作收件箱。

## login / whoami / version

### `login --email <EMAIL> --server <HOSTNAME> [--password-stdin]`

- 联网：用 FolderSync 验证凭据；成功后把密码写入平台凭据库（macOS Keychain 通用密码项 /
  Windows Credential Manager；Linux 无可用系统凭据库，写入失败并保持配置不变），再原子保存配置
  （Unix 0600；Windows 用户 ACL）。验证或凭据库写入失败不修改配置。
- 安全提示：macOS 使用原生 Security framework（不调用系统 `security`，密码不出现在命令行参数）；
  Windows 使用 Credential Manager API。用户输入仍应走 stdin/交互/凭据库，不要自行在命令行拼接密码。
- 密码来源：`--password-stdin` 读 stdin 第一行；否则要求 TTY 交互输入（不回显；交互
  读取期间 Unix Ctrl-C/SIGTERM 恢复回显并以 130/143 退出；Windows Ctrl-C/Ctrl-Break 恢复回显并以
  130 退出，无 SIGTERM）。非 TTY 又未用 `--password-stdin` 会报配置错误。
- 校验：email 必须是 `local@domain`（归一化为小写）；server 必须是裸主机名（拒绝 `https://`、端口、
  路径、查询串/userinfo、空白/控制字符）；密码不能为空/纯空白/含控制字符。
- 同一账号重复 login 保留合法 `device_id`；换成不同邮箱替换配置并生成新 `device_id`，旧凭据库条目
  保留并在 stderr 提示。
- 输出：human `Logged in as <email> on <server> (device_id: ..., device_type: eascli)`；JSON
  `{email, server, device_id, device_type}`。

### `whoami`

- 仅读本地配置，不联网、不打开数据库；未配置/未登录退出 1。
- human 逐行 `email:` / `server:` / `device_id:` / `device_type:`；JSON 同 `login` 的
  `{email, server, device_id, device_type}`。

### `version`

- 不读配置、不联网；`version --json` 输出 `{"name":"eas-cli","version":"..."}`；human 输出
  `eas-cli <version>`。`--version` 行为相同（不支持 `--json`）。

## folders

- 联网：`FolderSync(SyncKey=0)`，需要凭据；同时尽力读取本地 DB 的该账号消息计数（无 DB / 无账号
  数据时计数为 0，不创建 DB）。**不把文件夹写入本地表**（本地文件夹表由 `sync` 每次先 FolderSync
  刷新；`watch` 校验监听目标时只用已有本地表，检测到变化进入同步流程才刷新）。
- human：每行 tab 分隔 `<server_id>\t<display_name>\t<type_name>\t<total>\t<unread>`。
  类型名：1 通用、2 收件箱、3 草稿箱、4 已删除、5 已发送、6 发件箱、7 任务、8 日历、9 联系人、
  10 便笺、11 日志、12 垃圾邮件，未知为 `Type(n)`。
- JSON 数组元素：`server_id`, `parent_id`, `display_name`, `type`(u8), `type_name`, `total`, `unread`。

## sync

`eas-cli sync [-f/--folder <NAME>] [--all]`

- 联网：先 `FolderSync(SyncKey=0)` upsert 本地文件夹表；再逐文件夹增量 `Sync`。
- 目标：默认收件箱（按类型 type=2 解析，不硬编码 server_id；`1` 只是常见示例值）；`-f`
  显示名/server_id/类型名；`--all` 同步邮件类文件夹（type 2,3,4,5,12）。`-f` 与 `--all` 互斥
  （clap 用法错误，退出 2）。
- 增量：每个文件夹用本地 SyncKey；空响应 = 无变化保留 key；SyncKey 失效（Status 3/4/9）自动清 key
  从 `"0"` 重新 bootstrap 一次；`MoreAvailable` 翻页到 `max_pages`，达到上限时 JSON 为
  `hit_max_pages=true`，human 在 stdout 摘要中追加 `warning: reached max_pages ...`（再跑一次
  sync；`--quiet` 会抑制该警告）。
- 进度：human 模式进度写 stderr（`syncing <name> (<id>)...`），结果摘要写 stdout；`--quiet` 抑制
  两者；`--json` 不输出进度；`--quiet --json` 仍输出 JSON。
- human 每个文件夹一行：`<folder> (<server_id>): adds=N updates=N deletes=N pages=N sync_key=K`
  （额外 `(re-bootstrapped)`），末尾 ` (X ms)`。
- JSON：`{"folders":[{"folder_id":1,"folder":"收件箱","server_id":"42","folder_type":2,
  "adds":0,"updates":0,"deletes":0,"pages":1,"final_sync_key":"...","hit_max_pages":false,
  "rebootstrapped":false}],"elapsed_ms":123}`。
- 无邮件文件夹时 human 输出 `no mail folders to sync`。

## list

`eas-cli list [-f/--folder <NAME>] [--unread] [-n/--limit <N>] [--search <TEXT>] [--reverse]`

- 仅本地（不发网络请求）；需本地 DB 与当前账号数据（先 `sync`）。默认收件箱（type=2 解析，不硬编码
  server_id 1）。配置有效但无本地库时会先创建/打开 SQLite（可能初始化或迁移 schema），再因缺当前
  账号数据退出 1（无配置时在配置加载阶段退出，不建 DB）。`list` 无目标位置参数（`list 1` 为 clap
  用法错误，退出 2）。
- `--limit` 默认 20；`--unread` 仅未读；`--search TEXT` 对 subject/from/body 做子串过滤
  （`%`/`_`/`\` 按字面匹配，ASCII 大小写不敏感）；`--id` 兼容保留为无操作（id 列已始终显示）；
  `--reverse` 按旧→新展示（`reversed` 时 `LIMIT` 取最旧的 N 条），但 seq 仍按由新到旧排名。
- human 表格列：`#`（seq）、`id`（本地 message id）、`日期`（本地时间 `%Y-%m-%d %H:%M`）、
  `发件人`、`主题`、`已读`（已读/未读）。
- JSON 数组，元素是 `SeqMessage`：`seq` + 平铺的 message 字段：
  `id`, `folder_id`, `server_id`, `subject`, `from_addr`, `to_addrs`, `cc_addrs`, `received_at`,
  `read`, `importance`, `message_class`, `body_text`, `body_state`, `html_state`, `body_is_html`,
  `has_attachments`, `smime`, `attachments`。**不含 `body_html`**。

## search

`eas-cli search <QUERY> [-f/--folder <NAME>] [--unread] [-n/--limit <N>]`

- 仅本地（不发网络请求）；本地 SQLite LIKE 子串匹配 subject/from/body_text（ASCII 大小写不敏感，
  `%`/`_`/`\` 转义）；与 `list` 一样会打开并可能创建/迁移本地 DB。
- `QUERY` 不能为空/纯空白（clap 用法错误，退出 2）。不给 `-f` 时跨当前账号全部本地文件夹。
- 排序 `received_at DESC, id DESC`；`-n/--limit` 默认 20。
- human 表格列：`id`、`文件夹`、`日期`、`发件人`、`主题`、`已读`；无结果输出 `no messages found`。
- JSON 数组元素：平铺的 message 字段（同上，**无 `seq`、无 `body_html`**）+ `folder_server_id`,
  `folder_name`。

## read

`eas-cli read [TARGET] [--id] [--latest [--reverse]] [-f/--folder <NAME>] [--fetch] [--html | --agent | --open [--allow-remote] [--print-path]]`

- `TARGET`：默认 seq（文件夹内 1 = 最新）；非数字/0/负数报 `invalid input`；越界报
  `configuration error`（`message sequence N not found ...`）；均退出 1，不是 2。
  `--id` 时在当前账号范围内解析本地 message id（纯数字优先）或 ServerId 唯一前缀，忽略 `-f`；其他
  账号消息视为未找到。`--latest` 取当前文件夹最新；`--reverse` 必须配 `--latest` 并取最旧。
  `--latest` 与 `TARGET`/`--id` 冲突（退出 2）。
- **模式兼容矩阵**（未列出的组合退出 2）：
  - 默认（无展示 flag）= P15 human 终端富文本；
  - `--agent` 单独使用即输出 schema v1 JSON（与 `--json`/`--html`/`--open` 互斥，全局 `--json` 也互斥）；
  - `--open` 可与 `--allow-remote`、`--print-path` 组合（与 `--json`/`--agent`/`--html` 互斥；后两者
    仅与 `--open` 同用）；
  - `--html` 单独使用 = 旧原始 HTML 输出；**`--html --json` 必须保留旧语义**（旧 JSON，含 `body_html`）；
  - `--json` 单独使用 = 旧原始 JSON；`--fetch`、`--id`、`-f`、`--latest/--reverse` 可与任一合法模式组合。
- **默认 human（P15 终端富文本）**：
  - 输出顺序：邮件头（主题/From/To/Cc/时间/S/MIME 状态/附件摘要）→ AST 正文 → 附件/内嵌图清单
    → `Warnings:`（如有）。
  - AST 正文：段落/列表/标题/强调用 ANSI 粗/斜/下划线/颜色/反显近似，`NO_COLOR` 禁用全部自身 ANSI；
    链接 `文本 (URL)`；表格按终端宽度用 `unicode-width` 对齐 CJK，超宽先压缩/换行，仍超宽降级逐行
    卡片并提示 `eas-cli read --open`；引用缩进/分隔；内嵌图占位 `[内嵌图片: 文件名]`（不联网取图）。
  - 所有终端输出（主题/地址/正文/表格/链接/附件名/warning）先净化 C0/C1 控制字符与 ESC/CSI/OSC，
    `NO_COLOR` 不替代净化；纯文本邮件按段落/等宽换行；S/MIME 状态与 warning 照常显示。
- **`--agent`（schema v1，`body.format:"eas-blocks-v1"`）**：
  - 独立使用即输出 UTF-8 JSON（无需 `--json`）；稳定排序、无 ANSI/原始 HTML/CSS；错误写 stderr，
    stdout 不输出半截 JSON。
  - 顶层字段：`schema_version`(1)、`id`、`folder`、`server_id`、`subject`、`from`、`to`、`cc`、
    `date`（由 `received_at` 规范化为 RFC3339 UTC 或 `null`）、`body{format,blocks}`、`links`、
    `attachments`、`inline_images`、`smime`、`warnings`、`truncated`。
  - 地址：`{name,address}`（均可 null）；可解析时填解析结果，失败时 `name:null`、`address` 保留
    trimmed 原文；缺失 `from` 为 `{name:null,address:null}`，数组为空。
  - blocks：`paragraph{text}`、`list{ordered,items}`、`table{headers,rows,spans?}`（`headers` 可为空
    数组；`rows` 二维字符串数组；`spans` 仅数据行合并源 `{row,col,rowspan,colspan}`，0-based 相对
    剔除表头后的数据网格）、`image{name,content_id,alt}`（不内联 base64）、`code{text}`；所有 block
    可带 `quoted:true`（引用历史）；不嵌套引用块；文本均经共享净化。表格上限/嵌套表降级/多行
    `<thead>`/表头判定/引用识别规则见 `DESIGN.md` §6.1.2。
  - 附件统一对象 `{id,name,size,inline,content_id,source,index}`：`source:"message"` 时 `id` 为本地
    附件 id、`index:null`；`source:"smime_inner"` 时 `id:null`、`index` 为内层 0-based；`name` 缺失
    时用 `attachment-<n>` 兜底；`inline_images` 仅正文实际引用的 `inline:true` 项，按出现顺序去重。
  - `smime`：`null` 或独立投影 `{kind,status,backend,signer,warning,error}`（`signer` 为
    `{subject,issuer,email}` 或 null；不含 `body_text`，正文统一在 `body.blocks`）；旧 `--json` 的
    `smime` 结构（包含 `body_text` 等）不变。
  - 兼容规则：破坏性变更（删除/改名/改类型/改语义/新增必填字段/改排序）必须递增 `schema_version` 并
    同步升级 `body.format`；v1 内仅追加可选字段或新 block type，消费者应忽略未知字段、跳过未知
    block type 而不崩溃。
- **`--open`（本地可视化预览）**：
  - 生成 `<数据目录>/preview/<account_hash>/<message_id>-<server_id_hash>/`：`index.html`（头信息栏：
    主题/From/To/Cc/时间/S/MIME 状态/附件列表与大小/warnings，全部 HTML 转义）、`body.html`（净化后的
    原 HTML DOM；纯文本用严格转义 `<pre>`）、`.eas-cli-preview.json` marker（`version`、`tool`
    `eas-cli-preview`、`account_hash`、`folder_id`、`message_id`、`server_id`、`server_id_hash`、
    `created_at`）；S/MIME 内层附件另写安全名 `attachment-<n>.<ext>` 或 `attachment-<n>.bin`。
  - 结构/CSP：外壳用 `<iframe id="mail-body" sandbox="" src="body.html">` 隔离正文（无任何
    `allow-*`）；外壳 CSP `default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src
    'none'; base-uri 'none'; form-action 'none'; object-src 'none'; connect-src 'none'; frame-src
    file:`，`body.html` CSP `default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src
    'none'; base-uri 'none'; form-action 'none'; object-src 'none'; connect-src 'none'; frame-src
    'none'`。
  - 净化：DOM allowlist 剥离 `script`/`iframe`/`frame`/`object`/`embed`/`form`/`base`/`meta`/`link`/
    `svg`/`math`/`template`/`noscript`、所有 `on*` 事件、`srcdoc`/`srcset`/`formaction`/`ping`/
    `background`、`javascript:`/`vbscript:`；原始 HTML 自带 `data:` URL 一律剥离（仅保留 `cid:` 占位）；
    `a href` 仅 `http`/`https`/`mailto` 并加 `rel`；`img` 仅允许 CLI 写回的 `data:image/(png|jpeg|
    gif|webp)`（或 `--allow-remote` 的 https），禁止正文出现 `file:` 链接；CSS 仅保留安全声明白名单，
    拒绝 `@import`/`url()`/`image-set()`/`expression()`/`behavior`/`javascript:`。
  - 内嵌图片：取正文引用的 `cid:`（本地 `local_path` 优先，否则幂等 ItemOperations Fetch；需要时解析
    凭据）按文件头魔数识别 PNG/JPEG/GIF/WebP 后内嵌 `data:image/...;base64,...`；S/MIME 内层 CID 还要
    魔数与 `InnerPart.mime` 一致。上限：`MAX_INLINE_IMAGE_COUNT=100`（去重后唯一 CID）、
    `MAX_INLINE_IMAGE_BYTES=10 MiB`（单张原始字节）、`MAX_INLINE_IMAGE_TOTAL_BYTES=50 MiB`（累计原始
    字节）；超限/识别失败/SVG/取回失败显示占位 + warning，不阻断页面。
  - 远程资源：默认远程图片存为 `data-eas-remote-src` 占位（仅 `img`、值转义、永不加载）并在头栏
    warning；`--allow-remote` 仅把正文 CSP 的 `img-src` 改为 `data: https:` 并恢复 HTTPS 图片（仍禁
    脚本/外部 CSS/字体/`file:`）。
  - 附件边界：普通 DB 附件一律 fail-closed 不生成 `a href`（即使本地已缓存），只列清单并提示
    `eas-cli download --id <message_id> <attach-id>`；S/MIME 内层附件仅当 `InnerPart.mime`、规范化
    扩展名与魔数三者一致且属于 `{png,jpg,jpeg,gif,webp}` 时写 `attachment-<n>.<ext>` 并允许头栏链接，
    否则写 `attachment-<n>.bin` 且无链接（HTML/XHTML/SVG/XML/JS/宏/PDF 等不可点击）。`download` 不
    寻址内层附件，可通过预览目录获取。
  - 预览文件管理：临时目录 `.tmp-<key>-<pid>-<nonce>/`；替换时最终目录先改名 `.old-<key>-<nonce>/`
    → 临时目录原子改名为最终 → 删除 `.old`；第二步失败还原 `.old` 并删临时，还原失败留待启动清理。
    锁 `<account_hash>/.locks/<key>.lock` 为持久零字节文件 + OS 级排他锁（`File::try_lock`），获取
    失败每 100ms 轮询最多 30 秒，超时报错（exit 1）且不破坏已有目录；`.tmp`/替换/回滚/启动清理均持锁。
    启动清理删除 stale `.tmp`，按 marker 校验恢复/删除 `.old`，并删除 marker 校验通过且 `created_at`
    超过 `PREVIEW_RETENTION_DAYS=7` 的最终目录；不碰其他目录/文件；Unix 0700/0600，Windows 受保护
    DACL，拒绝 symlink/junction/reparse point；不把预览内容写回 SQLite。
  - 输出/启动：macOS `open`、Windows `ShellExecuteW`、Linux 尝试 `xdg-open`（best-effort）。成功
    `opened: <index.html 绝对路径>`；失败 `preview: <index.html 绝对路径>` + warning，exit 0；
    `--open --print-path` 不启动浏览器，stdout 仅一行 `index.html` 绝对路径（无其它装饰）。
- **旧模式（`--html` / `--json` / `--html --json`）**：
  - Fetch 行为保持旧语义：默认模式在 `--fetch` 或 `body_state != full` 时 Fetch 纯文本；`--html`
    在 `--fetch` 或 `html_state != full` 时 Fetch HTML 并缓存（不转文本），`--html --fetch` 同时刷新
    纯文本与 HTML；已知 S/MIME 加密邮件自动路径跳过正文/HTML Fetch 并写 `fetch_warning` /
    `html_fetch_warning`。
  - 旧 human（默认无展示 flag 的旧视图仅 `--html` 走 legacy 输出）：头 `ID (ServerId)`、From、To、
    Cc、Subject、Date、Attachments、S/MIME 状态/警告/错误，空行后正文或 `(empty body)`；`--html`
    显示原始 HTML；权威 S/MIME 正文（opaque signedData/成功解密的内层载荷）仍只显示
    `smime.body_text`，空则 `(empty body)`，不回退缓存 HTML。
  - 旧 JSON（`--json` 或 `--html --json`）：消息字段 `id`, `folder_id`, `server_id`, `subject`,
    `from_addr`, `to_addrs`, `cc_addrs`, `received_at`, `read`, `importance`, `message_class`,
    `body_text`, `body_state`, `html_state`, `body_is_html`, `has_attachments`, `attachments`；追加 `body_html`
    （无缓存为 `null`，key 始终存在）、`fetched`, `truncated`, `fetch_warning`, `html_fetched`,
    `html_truncated`, `html_fetch_warning`, `html_fallback_used`, `smime_hint`, `smime`（无结果时为
    消息原值通常 `null`；有结果对象：`kind` encrypted|signed、`status`
    decrypted_and_verified|decrypted|verified|verification_failed|unverified、可选 `backend`
    `openssl_pfx`/`openssl`/`security_cms`/`windows_store`、`signer{subject,issuer,email}`、
    `body_text`、`warning`、`error`）。
- **正文/HTML Fetch 与 S/MIME 策略（P15 默认/`--agent`/`--open`）**：
  - 非 S/MIME 与顶层 detached 签名：`body_html` 缺失/为空或 `html_state != full` 时，即使
    `body_text` 非空也 ItemOperations Fetch `BodyPreference Type=2`，成功后缓存并使用 HTML；
    Fetch 认证/网络/协议错误或凭据解析失败时，本地有可用正文/HTML/S/MIME 则 warning + exit 0 降级
    （优先缓存 HTML/`body_text`），否则沿认证错误码退出；纯文本邮件走文本路径。
  - S/MIME 路由按 CMS 结构与 MIME 层级（`smime.p7s`/`smime.p7m` 只是容器名）：顶层加密
    （enveloped-data）或顶层 opaque signedData 使用权威内层 MIME（§6.1.6；HTML/纯文本/内嵌 CID/
    附件），不回退外层缓存正文/HTML，也不发外层 Type=2 Fetch；顶层 detached 签名走外层正文并展示
    验签状态；解密/验签内层中的 `multipart/signed`/opaque 继续按权威内层递归。
  - `--fetch`：非 S/MIME/顶层 detached 强制重取外层 Type=2（detached 重新验签）；顶层加密/opaque
    绝不发外层 Type=2，且绕过本地 S/MIME 附件缓存，重新 ItemOperations Fetch 对应 `smime.p7m`/
    opaque `smime.p7s` 后重新解密/验签；重取/解密失败时保留旧附件结果 + warning，否则输出 S/MIME
    错误/warning（exit 0），两种情况都绝不回退外层缓存正文/HTML。
  - 旧 `--html`/`--json`/`--html --json` 的 Fetch 与 S/MIME 行为不变（`--html --fetch` 刷新纯文本+
    HTML、加密邮件自动路径跳过外层 Fetch 等）。
- **凭据与离线条件**（两条独立路径，**正文阶段先执行**）：
  1. 正文/HTML 阶段：仅在需要 Fetch 时解析密码并联网；凭据解析阶段 `Error::Auth` 失败（不是 Fetch
     期间 HTTP 401/403）时，本地有可展示内容（非空 `body_text`、已缓存 `body_html` 或本地可读
     S/MIME 附件）则降级为 warning 并展示本地内容（退出 0）；本地无任何可展示内容时正文阶段直接
     报错（退出 3），**不会进入 S/MIME 附件处理**。Fetch 期间 HTTP 401/403 已按 Fetch 失败降级为
     warning + 退出 0（不是一般命令的退出 3）。
  2. S/MIME 附件/内层：只有正文阶段通过后才处理。检测到 `smime.p7m`/`smime.p7s`（或消息 `smime`
     字段）时，若本地 `local_path` 可读则不解析凭据、不联网；否则即使正文与 HTML 都已 `full`，也会
     解析凭据并尝试 ItemOperations Fetch 附件。此阶段失败（凭据解析、Fetch——含 Fetch 期间 401/403
     ——或身份复查错误）降级为 `smime.status=unverified` 并带 `smime.error`，退出 0。解密/验签成功
     后的 `InnerMime` 仅在内存持有（总量上限 64 MiB，不落临时文件、不写 DB）。
  3. `--open` 的内嵌 CID 图片取回：本地缓存优先，否则需要时解析凭据 Fetch；单图失败/超限占位 +
     warning，不阻断页面（exit 0）。
  因此不能仅凭 `body_state=full`/`html_state=full` 断定 `read` 完全离线；严格离线用
  `show`/`list`/`search`/`attachments`，或用 `read` 前确认正文/HTML、S/MIME 附件（及 `--open` 所需
  CID 图片）都已本地缓存。
- 身份复查：正文 Fetch 前后、S/MIME 附件本地读取/Fetch 前后会按完整消息/附件身份复查；消息删除、
  替换或 id 被复用时在操作前报错：
  - 目标解析阶段、正文/HTML 阶段以及 `download` 的附件身份复查：顶层报
    `configuration error: message ... no longer exists or has changed locally...`（或 `download` 的
    `attachment ... is no longer available ...`），退出 1；
  - 正文阶段通过后进入 S/MIME 附件处理时的身份复查错误：被捕获为 `smime.status=unverified`、
    `smime.error=configuration error: ...`，human 显示 `S/MIME error: configuration error: ...`，
    命令仍退出 0（S/MIME 附件错误文本为 `attachment ... in message ... no longer exists or has
    changed locally...`）。
- 失败降级：S/MIME 解密/验签失败沿用现有行为（展示错误/warning 并 exit 0，不崩溃）；正文 Fetch
  认证/网络/协议错误转 warning + exit 0；预览锁超时 exit 1；浏览器启动失败输出 `preview:` + warning
  exit 0。`S/MIME` 失败时不冒充 `verified`；detached 签名可能为 `verification_failed`，但不存在时
  仍展示外层正文。
- 常见报错：`configuration error: no local mailbox data ... run eas-cli sync first`；`invalid input:
  invalid message target ...` / `invalid input: invalid sequence number 0 ...`（非数字/0/负数）；
  `configuration error: message sequence N not found in folder ... (folder has N message(s))`
  （越界）；`configuration error: ambiguous message id prefix ...`（`--id` 前缀不唯一）。

## show

`eas-cli show [TARGET] [--id] [--latest [--reverse]] [-f/--folder <NAME>]`

- 仅本地（读 DB，可能创建/迁移本地 DB；不 Fetch、不联网、不取凭据、不输出正文）。目标解析同 `read`
  （`--id` 在当前账号范围解析且忽略 `-f`，其他账号视为未找到）。
- human 逐行：`seq`, `id`, `server_id`, `folder_id`, `folder_name`, `folder_server_id`,
  `received_at`, `from_addr`, `to_addrs`, `cc_addrs`, `subject`, `read`, `importance`,
  `message_class`, `body_state`, `has_attachments`, `smime`, 可选 `smime_hint`, `attachments`
  （`-` 或数量 + 每项 `id/display_name/file_reference/size/is_inline/content_id/local_path`）。
- JSON 对象：`seq`, `id`, `folder_id`, `folder_name`, `folder_server_id`, `server_id`,
  `received_at`, `from_addr`, `to_addrs`, `cc_addrs`, `subject`, `read`, `importance`,
  `message_class`, `body_state`, `has_attachments`, `smime`, `smime_hint`, `attachments`。

## attachments

`eas-cli attachments <TARGET> [--id] [-f/--folder <NAME>]`

- 仅本地（不发网络请求；打开 DB 可能创建/迁移 schema）；目标解析同 `read`（`--id` 在当前账号范围
  解析且忽略 `-f`，其他账号视为未找到）。
- human：空输出 `no attachments`；否则表格 `id / display_name / size / file_reference / local_path`。
- JSON：`StoredAttachment` 数组，元素 `id`, `display_name`, `file_reference`, `size`, `is_inline`,
  `content_id`, `local_path`（缺失字段为 `null`）。

## download

`eas-cli download <TARGET> <ATTACH_ID> [-o/--output <PATH>] [--id] [-f/--folder <NAME>]`

- 联网：解析凭据后用 ItemOperations Fetch（幂等）取 `FileReference`，base64 解码落盘，并更新 DB
  `attachment.local_path`。
- `<TARGET>` 解析同 `read`（`--id` 在当前账号范围解析且忽略 `-f`，其他账号视为未找到）。
- `<ATTACH_ID>`：本地 attachment id（纯数字优先匹配）或 `file_reference` 精确/唯一前缀。
  - **找不到**时错误为 `attachment not found in message <id>: <query>; run \`eas-cli attachments
    --id <id>\` to list available attachments`，**不列候选**；`attachments` 的 id 参数按 seq 解析，
    因此提示必须带 `--id` 才指向该本地邮件 id；排查前先核对当前账号归属。
  - **精确/前缀匹配歧义**时才列出候选（最多 8 项，格式 `id=... file_reference=...`；超过 8 项
    追加 `, ...`），用更长的 `file_reference` 前缀或本地附件 id。
  - 文档里的尖括号是占位说明：实际命令写附件 id（如 `17`）或加引号的 `file_reference` 前缀，
    不要直接输入 `<...>`（shell 会当作重定向）。
- 目标路径：
  - 默认：`attachments_dir/<safe_server_id>/<sanitize_file_name(display_name)>`：控制字符/`/`/`\`
    替换 `_`，去首尾空白和点，`..`→`_`，空则 `attachment`，限制长度；重名/清洗后同名按大小写
    不敏感判断追加 `-2`、`-3`…（避开其他附件的 `local_path`）。默认附件目录及其 server_id 子目录
    必须是真实目录：拒绝 symlink、junction、reparse point 或普通文件（错误 `refusing to use
    attachment directory that is not a real directory ...`；Windows 还检查已存在的祖先目录），
    不存在时创建。
  - 默认重下同一附件复用 `local_path` 的条件：**候选默认路径与当前 `local_path` 相同**（通常此前
    就是按默认路径下载的）。此前用 `-o` 指到默认目录之外的 `local_path`，下一次默认下载不保证
    复用该路径（会按默认目录规则重新选路径并更新 `local_path`）。
  - 显式 `-o`：写到指定路径，自动创建父目录；拒绝空、尾部路径分隔符（`/`，Windows 含 `\`）、
    含 `..`、非 UTF-8。父目录在联网前按默认目录同样规则校验（拒绝 symlink/junction/reparse point/
    非目录；Windows 还检查已存在的祖先目录），不存在时创建；已存在目标本身不做该检查（会先备份后
    覆盖）。使用前先确认父目录和已存在目标可信（在用户授权范围内）。
- 落盘与失败保证：Fetch/路径/解析校验失败不写文件、不改 DB；成功取回字节后：目标已存在时先备份
  （同目录隐藏 `.name.bak-...`）→ 同目录临时文件原子写（`create_new` + fsync + rename/replace）→
  更新 DB。DB 更新失败时：若覆盖了旧文件，仅当当前文件仍是本次写入内容才恢复旧备份；若当前文件
  已被其他写入改变，则保留当前文件与备份并报错；备份缺失时不会先删除当前文件。本次新建的文件
  仅在内容仍为本次写入时清理（被其他写入改变则保留并报错）。DB 成功后删除备份失败也会报错
  （`local_path` 已记录、文件与备份保留）。
- 并发锁：默认路径选择、备份、写入、DB 更新/回滚在锁内串行化；Unix 为进程内互斥 + 父目录
  `flock`（同机跨进程），非 Unix 仅进程内互斥，不提供跨进程保证。
- 身份复查：Fetch 前后与持锁后按完整消息/附件身份复查；消息/附件消失或 id 复用时报错
  `message ... no longer exists or has changed locally` 或 `attachment ... is no longer available
  in message ...; run \`eas-cli sync\` and retry`。
- 响应字节数与元数据 `size` 不一致不失败，给 `size_mismatch=true` 与 warning；0 字节且元数据无
  `size` 也给 warning。
- human：`Saved: <path>`、`Bytes: <n>`，有 warning 时 `Warning: ...`。
- JSON：`path`, `bytes`, `size_mismatch`, `warning`，以及平铺的 attachment 字段
  （`id`, `display_name`, `file_reference`, `size`, `is_inline`, `content_id`, `local_path`）。

## send

`eas-cli send [--subject <TEXT>] [--body <TEXT> | --body-file <PATH>] [--to ADDR]... [--cc ADDR]...
[--bcc ADDR]... [--reply-to <LOCAL_ID>] [--all] [--no-quote] [--html] [--attach PATH]...
[--dry-run] [--no-save-sent] [--sign] [--encrypt] [--pfx PATH] [--pfx-password-stdin]`

`eas-cli send --eml <FILE> [--fix-from] [--dry-run] [--no-save-sent] [--json]`

- 参数规则：无 `--reply-to` 时 `--subject` 与 `--body`/`--body-file` 必填，缺正文/主题退出 2；
  有 `--reply-to` 时均可省略并自动推导（`--no-quote` 无正文退出 1）。`--body` 与 `--body-file` 二选一；
  `--body-file -` 读 stdin，且不能与 `--pfx-password-stdin` 同用（`invalid input`，
  退出 1，不是 clap 退出 2）。收件人 `--to`/`--cc`/`--bcc` 可重复、可用逗号分隔；To/Cc/`--bcc`
  合计至少一个（退出 1；仅 `--bcc` 也允许）。地址不得含空白/控制字符/`<>,`，须形如 `local@domain`；
  自动推导跳过非法项并 warning，显式地址非法退出 1。主题/附件名不能含 CR/LF/NUL 等控制字符。
- `--reply-to <LOCAL_ID>`：原邮件本地 `message.id`（正整数、当前账号、非草稿），不是 seq/ServerId。
  自动推导 `Re:` 主题、Reply-To/From 收件人、引用正文与 `In-Reply-To`/`References`；显式
  `--to/--cc/--subject/--body/--body-file` 覆盖自动值（含显式空串清空）；`--all`/`--no-quote`
  仅配 `--reply-to` 可用；原邮件线程头按需 MIME Fetch 并缓存 schema v4（`--dry-run` 不 Fetch）。
  输出在原有 JSON 上固定增加 7 个回复字段：`reply_to_id`、`original_server_id`、
  `original_message_id`、`in_reply_to`、`references`、`threading_unavailable`、`warnings`。
- 正文：默认 `text/plain; charset=utf-8`；`--html` 为 `text/html; charset=utf-8`。有 `--attach`
  时为 `multipart/mixed`，附件 base64、`Content-Disposition: attachment`，Content-Type 按扩展名推断
  （未知 `application/octet-stream`，如 `pdf`/`png`/`docx` 等）。中文主题与文件名做 RFC 2047 编码。
  skill 规则：发信默认写 HTML 邮件，总是显式传 `--html` 并写 HTML 正文，只有用户明确要求纯文本时才用纯文本。
- 头：From（当前账号）、To（非空才写）、Cc（非空才写）、Bcc（非空才写，供服务器路由）、Subject、
  Date、Message-ID、MIME-Version。**Bcc 地址只出现在提交给服务器的 raw MIME；成功输出
  （human/JSON）、`--dry-run` 和 MIME 摘要只显示 Bcc 数量**（`bcc_count` /
  `Bcc: (N recipients)`）。错误路径中，隐藏 Bcc（不在 To/Cc/From 中可见的 Bcc）在证书查找/校验
  相关错误（包括可见收件人原因文本、GAL 直接错误和自身证书兜底错误）中以 `[redacted]` 替换；
  可见收件人的地址/原因仍可能正常显示。
- `--dry-run`：仍需 config + account、能读 body/附件；不联网、不取账号密码、不读 pfx/证书，不查
  证书。输出 MIME 头摘要 + 附件名列表 + MIME 字节数；S/MIME 模式还会输出 `Mode:` 与外层头（空
  payload）。耗时/Message-ID 每次不同。
- 真实发送：非幂等，只发一次不重试；HTTP 200 为成功。`--no-save-sent` 不加
  `SaveInSentItems=1`（默认加，但本服务器实测不生效）。skill 规则：真实发送默认加 `--bcc <自己>`
  （当前账号邮箱）留副本到收件箱以便确认发出；`send --eml` 与 `--bcc` 冲突，不适用。
- S/MIME：`--sign` 仅签名（opaque `application/pkcs7-mime; smime-type=signed-data`，文件名
  `smime.p7s`）；`--encrypt` 仅加密（`enveloped-data`，文件名 `smime.p7m`，AES-128-CBC）；两者同用
  为先签名后加密；都不给时用 `[smime] default_mode`（默认 plain）。Windows 未配置 pfx 时可使用
  `CurrentUser\My` 原生身份签名/原生 CryptoAPI 加密。详情见 `smime.md`。
- human：dry-run 首行 `dry run: MIME built, not sent`，随后 `Mode:`（非 plain 时）、头、附件、
  `MIME size: N bytes`。真实发送输出 `sent: 1 message (to N recipients)`。
- JSON：`sent`, `dry_run`, `to`, `cc`, `bcc_count`, `subject`, `attachments`（仅文件名数组）；
  非 plain 时有 `mode`（`sign`/`encrypt`/`sign_encrypt`）；`--dry-run` 时另有 `headers`
  （`[{name, value}]`，`Bcc` 值为 `(N recipients)`）与 `mime_bytes`（数值）。真实发送不含
  `headers`/`mime_bytes`。

### `send --eml <FILE> [--fix-from] [--dry-run] [--no-save-sent] [--json]`

- 原始 EML 直接走 raw `SendMail`（P13）；`--eml` 与
  `--to/--cc/--bcc/--subject/--reply-to/--all/--no-quote/--body/--body-file/--html/--attach/--sign/--encrypt/--pfx/--pfx-pass-stdin`
  冲突（clap 用法错误退出 2），`--subject`/`--body`/`--body-file` 必填条件对 `--eml` 豁免；
  `--fix-from` 仅配 `--eml` 可用（否则 clap 用法错误退出 2）。
- 文件与 From 校验（与 `draft import` 共用 `eml_import`）：
  - 文件必须是普通文件（拒绝 symlink/目录/设备/FIFO 与 `-` 标准输入）、非空、≤64 MiB、
    UTF-8/ASCII、CRLF-only、含 `\r\n\r\n`、顶层头块 ≤256 KiB，否则 `invalid input` 退出 1。
  - 顶层 `From` 必须恰好是一个合法地址（允许显示名），裸地址与当前配置账号大小写不敏感一致；
    不符（`top-level From address ... does not match the current account ...`）、缺失（`raw EML has
    no top-level From header ...`）、多个或非法（`raw EML has an invalid top-level From header ...`）
    默认 `invalid input` 退出 1，stdout 为空，stderr 给出当前账号、检测到的 From 与 `--fix-from`
    建议；此时不联网、不取凭据、不写本地库。
  - `--fix-from`：显式接受修正；已匹配时字节不变（`from_corrected=false`），否则删除所有顶层
    `From` 字段（含折叠续行）并在原位置（无 From 则头块最前）写入单行 `From: <当前账号>`；
    其它头/正文/附件/内层 MIME/S/MIME CMS 实体逐字节保留。绝不静默修正或交互提示。
- 收件人只从最终 MIME 顶层 `To`/`Cc`/`Bcc` 解析（支持折叠/重复头）：任一非法项或三者为空则
  `invalid input` 退出 1（不调用 SendMail）；不修改收件人头、不重签/加密。Bcc 头仅供服务器路由，
  输出只显示数量不展示地址。
- `--dry-run`：零网络、零凭据、零 DB/缓存写入（仍需配置账号与可读文件）；输出 send 的 dry-run
  结构（`headers` 中 `Bcc: (N recipients)`、`mime_bytes` 等）并增加 `from_*`/`attachments_unknown?`/`warning`。
  正式发送单次不重试；网络错误退出 4 并提示可能已被服务器受理；HTTP 200 不保证送达。
- 输出沿用 send 结构并增加：`from_corrected`、`from_original`、`from_final`；S/MIME 不透明信封或
  无法可靠解析 multipart 时 JSON `attachments_unknown=true`（human `Attachments: unknown`）；
  始终带服务器行为 `warning`（Message-ID 总被改写、缺 Date 补当前时间、重复原 Message-ID 可能
  静默不送达、投递时剥 Bcc 头、原 DKIM 头保留但不可假定有效、大邮件耗时较长、HTTP 200 不保证
  送达）。不输出正文与 Bcc 地址。

## reply

```text
eas-cli reply <TARGET> [--id] [-f/--folder NAME] [--body TEXT | --body-file PATH]
  [--html] [--attach PATH]... [--bcc ADDR]... [--all] [--no-quote]
  [--sign] [--encrypt] [--pfx PATH] [--pfx-pass-stdin]
  [--dry-run] [--no-save-sent] [--json]
```

- `TARGET` 规则同 `read`/`mark`（默认收件箱 seq；`--id` 本地 id/ServerId 前缀；`-f` 文件夹）；
  `reply` 不接受 `--reply-to`，也不接受 `--to/--cc/--subject`（需要覆写用
  `send --reply-to <LOCAL_ID>`）。
- 直接回复并发送，不创建草稿；`--body`/`--body-file` 可省略（引用原文），`--body-file -` 读 stdin
  且与 `--pfx-pass-stdin` 互斥；`--no-quote` 时必须显式提供正文（退出 1）。
- 收件人/主题/引用/线程头推导与 `send --reply-to` 相同；`--bcc` 可重复、不加逗号 delimiter；
  自动推导 To/Cc 为空且无 `--bcc` 时 `invalid input` 退出 1。`--all` 回复全部；`--dry-run`
  不联网、不取密码、不 Fetch 原邮件 MIME/正文、不写缓存，输出可能的 `threading_unavailable` 与
  `warnings`。skill 规则：回复（含 `send --reply-to`、`draft new --reply-to`）默认带 `--html` 写 HTML
  正文，只有用户明确要求纯文本时才不加 `--html`。
- JSON：在 send 输出字段上固定增加 7 个回复字段：`reply_to_id`、`original_server_id`、
  `original_message_id`、`in_reply_to`、`references`、`threading_unavailable`、`warnings`。
  human 显著打印 `threading_unavailable`/warnings；不展示 Bcc 地址/原邮件正文/凭据。

## draft（new / import / edit / send / delete）

```text
eas-cli draft new [--to ADDR]... [--cc ADDR]... [--subject TEXT]
  [--body TEXT | --body-file PATH] [--html] [--attach PATH]...
  [--reply-to <LOCAL_ID>] [--all] [--no-quote] [--json]
eas-cli draft import <FILE> [--fix-from] [--json]
eas-cli draft edit <TARGET> [--to ADDR]... [--cc ADDR]... [--subject TEXT]
  [--body TEXT | --body-file PATH] [--html | --text]
  [--attach PATH]... [--no-attach] [--id] [--json]
eas-cli draft send <TARGET> [--bcc ADDR]... [--sign] [--encrypt]
  [--pfx PATH] [--pfx-pass-stdin] [--dry-run] [--id] [--json]
eas-cli draft delete <TARGET> [--id] [--local] [--json]
```

通用规则：
- 固定操作**草稿箱文件夹（Folder Type=3）**，不使用 `-f`；`TARGET` 默认按草稿箱内顺序序号解析
  （1 = 最新），`--id` 按既有规则解析本地 message id 或 ServerId 唯一前缀（忽略文件夹限制，
  但仍须属于草稿箱目标校验）。本地没有草稿文件夹或草稿行时报错退出 1。
- 草稿写入协议：`Sync Add` 的 `ApplicationData` 只发 `AirSyncBase.Body{Type=4, Data=<完整
  RFC822 MIME，CRLF>}`（可选 `ClientId`）；**不**单独发 Email Subject/To/Cc 或 Body.Type=1/2
  （服务器会忽略，P11a 实测）。`draft edit` 不使用 `Sync Change`（对草稿内容不生效），而是
  **替换式** `Sync Add` 新草稿 + `Sync Delete` 旧草稿（`DeletesAsMoves=0` 永久删除）。
- `draft new/import/edit` 的 Add 与 `draft delete` 的 Delete 在请求前要求本地草稿文件夹已有
  `sync_state.sync_key`；缺失时先做 Sync bootstrap（`SyncKey=0`）取新 key（失败不改本地）；
  `Collection/Status=3`（SyncKey 失效）直接报错并提示先 `sync -f 草稿箱`，不重放 Add。变更请求
  （Add/Delete）非幂等、不自动重试；成功后保存响应中的新 SyncKey。
- `draft send` 先 `SendMail`，成功后才为 Sync Delete 读取/bootstrap SyncKey：缺失时先 bootstrap，
  成功则继续删除；只有 bootstrap 或后续删除失败才不删草稿（邮件已发出、草稿保留，按删草稿失败输出
  warning），均不阻止发信、不得重跑 `draft send`。
- Drafts 同步固定 `FilterType=0`（不受 `[sync] filter_type` 影响；`sync --all` 同），以便看到
  超过 3 个月的旧草稿。服务器不在增量 Sync 中回传 Delete 事件，Delete 成功后本地直接删行。
- `draft new/edit` 均**拒绝 `--bcc`**（EAS Sync 不回传 Bcc，无法往返）：`invalid input`（退出 1），
  提示改用 `draft send --bcc`。`--bcc` 仅 `draft send` 本次发送生效，输出只显示数量。
- 外部 S/MIME 草稿（`smime` 标记 signed/encrypted 或含 `smime.p7m`/`smime.p7s` 等特征）不支持
  `draft edit`/`draft send`，直接拒绝并提示（`draft delete` 仍可删除）。导入的原始 EML 草稿
  （本地 `body_state=import-incomplete`）检测到该 sentinel 时同样拒绝 `draft edit`/`draft send`
  （见 `draft import`）。
- 草稿附件发送/保留时始终按当前 `FileReference` 经 ItemOperations Fetch 取字节（不信任/reuse
  `local_path` 缓存）；取不到则拒绝操作，绝不静默按 0 附件继续。
- 所有失败/校验错误不包含正文、Bcc 或凭据（含 HTTP 服务端回显与 clap 参数错误脱敏）；发信、草稿
  Sync Add/Delete 等承载正文/收件人的请求出错时不回显服务端响应体摘要，3xx 也不回显 `Location` 头（只保留 HTTP 状态与错误分类），
  服务层脱敏另覆盖控制字符归一化、长串截断前缀与 HTML 实体转义；若服务端 reason 命中少于 4 字符的
  短敏感串，整段 reason 会退化为 `[redacted]`（调用方的本地上下文与恢复指引仍保留）。草稿命令在
  前置校验通过后都会打开本地 DB（可能需要迁移 schema）；`draft import` 的文件/From 校验失败发生在
  打开 DB 之前。

### `draft new [...]`

- 字段至少提供一个：`--to`/`--cc`/`--subject`/`--body`/`--body-file`/`--attach`/`--reply-to`，否则
  `invalid input` 退出 1（不是 clap 错误）。`--to`/`--cc` 可重复、可用逗号分隔；地址格式与
  `send` 相同；允许无收件人、空主题、空正文、无 From（CLI 始终写 From=账号邮箱）。
- `--reply-to <LOCAL_ID>` 自动推导主题/收件人/引用/线程头（规则同 `send --reply-to`），`--reply-to`
  本身满足至少一字段；`--all`/`--no-quote` 仅配 `--reply-to` 可用，`--no-quote` 允许空正文；
  显式 `--to ""`/`--cc ""` 可清空自动结果并允许空收件人草稿。线程头写入本地草稿行与 MIME，`draft edit`
  继承、`draft send` 重建 MIME 时保留；reply-origin 草稿输出固定增加 7 个回复字段（`reply_to_id`/
  `original_server_id`/`original_message_id` 为 null），普通草稿 JSON/human 保持旧格式。
- `--body` 与 `--body-file` 互斥（clap，退出 2）；`--body-file -` 读 stdin；`--html` 正文按
  `text/html` 存储，默认 `text/plain`（skill 规则：`draft new` 默认总是显式带 `--html` 写 HTML 正文，
  只有用户明确要求纯文本时才不写 `--html`）；`--attach` 可重复，附件以 `multipart/mixed` 写入 MIME。
- 本地先校验字段/附件并构造 MIME（取密码前）；随后 `Sync Add`，要求整体 Status=1、逐项
  `Status=1` 且 ServerId 非空；Add 成功后执行一次 Drafts 增量 Sync 读回服务器规范化结果（附件
  `FileReference`/大小、`DateReceived`、`Read=1` 等）。读回 Sync 失败时草稿已创建：输出
  `server_id` + `warning`，不重试 Add。
- 远端 Add 成功但本地插入行失败、Add 后 DB 读回失败或 ServerId 与本地已有行冲突：退出码 0，
  输出 `id=null`（human `id (not saved locally)`）或 `server_id` + warning，不重试 `draft new`；
  `sync -f 草稿箱` 导入。读回 Sync 失败/缺附件引用时输出 `server_id` + warning，后续发送/编辑会
  按当前 FileReference 重新 Fetch 附件，取不到则拒绝。
- human：首行 `draft created: id <id>, server_id <server_id>`，随后 `Folder:`、`Subject:`、
  `body_is_html=`、`Attachments: N (...)`，有 warning 时末行 `warning: ...`。
- JSON：`operation="draft_new"`, `id`（可为 `null`）, `server_id`, `folder`, `folder_server_id`,
  `subject`, `body_is_html`, `attachments[{name,size?}]`, `sync_key?`, `warning?`。

### `draft import <FILE> [--fix-from] [--json]`

- 读取原始 EML 并执行与 `send --eml` 相同的文件/结构/From 校验（见 `send --eml` 节）：仅普通文件
  （拒 symlink/目录/设备/FIFO 与 `-` stdin）、非空、≤64 MiB、UTF-8/ASCII、CRLF-only、含 `\r\n\r\n`、
  头块 ≤256 KiB；From 不符/缺失/多个/非法默认 `invalid input` 退出 1（不取凭据、不联网、不建草稿、
  不写库）；`--fix-from` 仅重写顶层 From、其余字节不变。无 `--dry-run`。
- `Sync Add Body.Type=4` 把原始 MIME 原样存入草稿箱（非幂等、不重试；网络/协议错误附带「结果可能
  未知，检查草稿箱」提示）；Drafts SyncKey/bootstrap 规则同 `draft new`；Add 成功后执行一次读回。
- 本地投影行带持久 sentinel `body_state=import-incomplete`（对已有本地行，`sync`/读信/回复回填不会清除），并保留
  `has_attachments`/`smime` 等元数据；`draft edit`/`draft send` 检测到该 sentinel 时拒绝
  （`configuration error` 退出 1，提示用 `send --eml`/`export`/其它客户端；已有本地行的 `sync` 不会解除保护）；
  `draft delete`/`read`/`show`/`export` 可用。本地投影缺失（如换机/新 DB 或 `draft delete --local` 后重新
  同步）按普通外部草稿处理，不在保护范围。
- 远端 Add 成功但本地插入/读回失败：退出码 0，`id=null`（human `(not saved locally)`）或 `server_id`
  + warning，不重试 `draft import`；用 `sync -f 草稿箱` 核对。
- human：首行 `draft imported: id <id>, server_id <server_id>, bytes <n>`，随后 `from_corrected:`、
  `from_original:`、`from_final:`、`note:`、可选 `warning:`。JSON：`operation="draft_import"`,
  `id`（可为 `null`）, `server_id`, `bytes`, `from_corrected`, `from_original`, `from_final`, `note`,
  可选 `warning`。不输出正文与 Bcc 地址；`note` 提示导入草稿受保护及用 `export`/`send --eml`。

### `draft edit <TARGET> [...]`

- **替换式编辑**：合并字段后构造完整新 MIME，先 `Sync Add` 新草稿，成功后 `Sync Delete` 旧
  ServerId（`DeletesAsMoves=0`）；成功后 **ServerId 改变**，默认序号由新行重新计算。
- 至少给一个变更参数（`--to/--cc/--subject/--body/--body-file/--html/--text/--attach/--no-attach`），
  否则 `invalid input` 退出 1。省略字段不变；`--to ""` / `--cc ""`（空列表）清空；`--subject ""`
  清空；`--body`/`--body-file` 省略不变；`--html`/`--text` 切换正文类型（互斥，默认保持原类型；
  skill 规则：默认显式 `--html` 写 HTML 正文，只有用户明确要求纯文本时才用 `--text`）；
  未给 `--attach` 保留现有附件（始终按当前 `FileReference` 经 ItemOperations Fetch 取字节，
  不信任 `local_path`），`--attach` 替换全部，
  `--no-attach` 清空（与 `--attach` 互斥）。`--body`/`--body-file` 互斥（clap）。
- 正文不全（Sync 截断）时先 Fetch 全文并判定原生 HTML（Type=1/2 内容差异；本地已知
  `body_is_html` 优先）；显式提供新正文（`--body`/`--body-file`）时无需 Fetch 旧正文。显示名地址
  按邮箱地址正确解析并保留；保留附件时尽量保留 `is_inline`/`Content-ID`；Fetch 严格校验响应类型/
  Data 完整，缺 Data 按错误处理，不用旧 HTML 缓存覆盖新正文。附件/正文读取失败在 Add 前报错
  （本地校验/读取退出 1；Fetch 认证失败保留退出 3、网络错误 4、协议/Status 错误 5），旧草稿不变。
- 失败语义：
  - Add 新草稿失败：直接报错，旧草稿保持不变。
  - Add 响应返回与旧草稿（或本地已有草稿）冲突的 ServerId：在 Delete 旧草稿前拒绝，因远端 Add
    已返回 ServerId，按部分成功**退出码 0**，输出 `server_id`、`old_draft_deleted=false` + warning，
    保留旧草稿与本地行；提示先 `sync`、不要重试 `draft edit`/`draft new`。
  - Add 成功但本地插入新行失败：不删旧草稿、保留旧行，**退出码 0**，`id=null`、新 `server_id`、
    `old_draft_deleted=false` + warning；不重试 `draft edit`；`sync -f 草稿箱` 导入后按需删旧。
  - Add 成功但 Delete 旧草稿失败：**退出码 0**，输出 `server_id`（新）、`old_server_id`、
    `old_draft_deleted=false` + `warning`；本地保留旧行并写入新行；不重试 Add；按 warning 手动
    `draft delete <旧> --id` 并 `sync -f 草稿箱` 核对。
  - Add+Delete 成功但本地删旧行失败：`old_draft_deleted=true` + warning，用
    `draft delete <旧> --id --local` 清理陈旧行，不重试 `draft edit`。
- human：首行 `draft edited: id <id>, new server_id <server_id>, old server_id <old_server_id>`，
  随后 `old_draft_deleted=`、`Folder:`、`Subject:`、`body_is_html=`、`Attachments:`，有 warning 时末行；
  本地未保存时 `id` 显示 `(not saved locally)`。
- JSON：`operation="draft_edit"`, `id`（可为 `null`）, `server_id`, `old_server_id`,
  `old_draft_deleted`, `folder`, `folder_server_id`, `subject`, `body_is_html`,
  `attachments[{name,size?}]`, `sync_key?`, `warning?`。

### `draft send <TARGET> [...]`

- 发送前校验草稿存在、非 S/MIME 草稿（signed/encrypted 或 S/MIME 附件特征直接拒绝）、至少 1 个
  收件人（To/Cc/`--bcc` 合计，否则 `invalid input` 退出 1，不调用 SendMail）、读正文/附件（缺正文
  全文时 Fetch；附件始终按当前 `FileReference` Fetch，不信任 `local_path`；Fetch 认证失败保留退出 3、网络错误 4、协议/Status 错误 5；
  取不到附件拒绝发送、不删草稿）。显示名地址按邮箱地址正确解析。复用 `send` 的 MIME / S/MIME 管线：
  `--sign`、`--encrypt`、`[smime] default_mode`、`--pfx`、`--pfx-pass-stdin`（规则同 `send`：
  `--pfx-pass-stdin` 不能与 `--dry-run` 同用，需要签名/加密且使用 pfx 身份；`--body-file` 不适用）。
  `--bcc` 仅本次发送加入 MIME，输出只显示数量。发送沿用草稿本身的正文类型；skill 规则要求
  `draft new`/`draft edit` 默认写 HTML，因此 `draft send` 默认也是 HTML。
- 顺序：`SendMail`（非幂等、不重试）→ HTTP 200 后对草稿执行 Sync Delete（`DeletesAsMoves=0`，此时
  才读取/bootstrap 草稿箱 SyncKey，缺失时先 bootstrap）并删本地行。SendMail 失败保留草稿并直接
  报错；SendMail 成功但删草稿失败（含 SyncKey bootstrap 失败）：**退出码 0**，`sent=true, draft_deleted=false` +
  `warning`，保留本地行，**严禁自动重试 SendMail**；服务器已删但本地删行失败时退出 0、
  `sent=true, draft_deleted=true, local_removed=false` + warning（失效缓存正文），提示用
  `draft delete <server_id> --id --local` 清理陈旧本地行；绝不重跑 `draft send`。
- `--dry-run`：仍需 config + 账号/本地草稿；不联网、不取密码、不读 pfx/证书、不 Fetch 服务器
  正文/附件（只输出基于本地缓存的 To/Cc/Bcc 数量/Subject/附件元信息/Mode 计划，可能非最新）；
  不发送、不删草稿。
- human：dry-run 首行 `dry run: draft send plan, not sent`；真实发送首行 `sent=true`、
  `draft_deleted=`、`local_removed=`；随后 `Draft: id ..., server_id ...`、`Folder:`、`To:`、`Cc:`、
  `Bcc: N recipient(s)`、`Subject:`、`body_is_html=`、`Attachments:`、可选 `Mode:`、warning。
  Bcc 地址永不出现在输出。
- JSON：`operation="draft_send"`, `sent`, `dry_run`, `draft_deleted`, `local_removed`, `id`,
  `server_id`, `folder`, `folder_server_id`, `to[]`, `cc[]`, `bcc_count`, `subject`, `body_is_html`,
  `attachments[{name,size?}]`, `mode?`（非 plain）, `sync_key?`, `warning?`。

### `draft delete <TARGET> [--id] [--local] [--json]`

- `Sync Delete` 固定 `DeletesAsMoves=0` 永久删除（不进入已删除文件夹）；响应要求整体 Status=1、
  逐项 `Status=1` 且 ServerId 匹配；成功后本地删除消息行及附件（服务器不回传 Delete 事件）。
  失败不修改本地。非幂等、不重试；网络/解析不确定时先 `sync -f 草稿箱` 核对再决定。
- 远端 Delete 成功但本地删行失败：退出码 0，`deleted=true, local_removed=false` + warning，失效
  缓存正文，提示不要重试远端删除，用 `--local` 清理本地行。
- `--local`：仅清理本地草稿行/附件（不联网、不取密码、不改 SyncKey；远端已删除但本地清理失败
  后的恢复）；成功输出 `deleted=false, local_removed=true` + warning（远端草稿可能仍存在）；本地
  行不存在或已变化则报错（先 sync）。与远端 Delete 二选一。
- human：远端删除首行 `draft deleted: id <id>, server_id <server_id>`，`--local` 首行
  `draft local row removed: id <id>, server_id <server_id>`；随后 `Folder:`、`deleted=`、
  `local_removed=`，有 warning 时末行。
- JSON：`operation="draft_delete"`, `id`, `server_id`, `folder`, `folder_server_id`, `permanent`
  （=deleted）, `deleted`, `local_removed`, `sync_key?`, `warning?`。

## mark / move / delete

三者都先做各自所需的本地校验（目标/文件夹；`mark`/`delete` 还需本地 SyncKey；请求编码），再取
凭据联网；网络请求均为非幂等、不重试。
`--id` 在当前账号范围解析本地 message id / ServerId 唯一前缀且忽略 `-f`，其他账号消息视为未找到；
同数据目录共享 DB、`--config` 不隔离，变更前仍用当前账号 `list`/`search`/`show` 核对目标归属。
本地状态变化与失败分类：
1. **明确拒绝**：仅限请求前本地校验失败，以及可信的失败 Status（如 Sync 整体/逐项失败 Status、
   MoveItems `Status != 3`）；本地邮件状态与 SyncKey 不变，服务器未执行。
2. **结果不确定**：网络错误/超时、响应异常/解析失败、响应校验不通过（缺响应项、缺/空 SyncKey、
   `SrcMsgId` 不匹配等）——服务器**可能已执行**。本地 `list`/`show` 只读本地缓存，不能证明服务器
   未执行；不要直接重试；优先 `sync` 相关文件夹，必要时用其他可信客户端核实。本地缓存可能仍是旧
   状态。
3. **服务器成功但本地 DB 更新失败**：命令可能退出 1，服务器已生效。`mark`/`delete` 的响应 SyncKey
   与本地已读/删除/relocate 更新在同一 SQLite 事务原子提交，任一步失败整体回滚，**不会出现
   SyncKey 与消息状态只提交一半的情况**；`move` 的本地 relocate 也是单事务。仍应 `sync` 核对，不要直接
   重复变更。

### `mark <TARGET> <--read|--unread> [--id] [-f/--folder <NAME>]`

- 需要源文件夹本地 SyncKey（先 `sync`）。`--read`/`--unread` 必须二选一。
- 发送 Sync `Commands.Change{Email.Read}`；要求整体 Status=1、非空 SyncKey、目标 Change 项 Status=1。
- 成功后在同一 SQLite 事务中保存响应 SyncKey 并更新本地 `read`（失败整体回滚；服务器已生效时的
  处理见上）。
- human：`marked message <local_id> (<server_id>) as read|unread, sync_key=...`。
- JSON：`{operation:"mark", message_id, server_id, read, sync_key, item_status}`。

### `move <TARGET> <FOLDER> [--id] [-f/--folder <NAME>]`

- `<FOLDER>` 为目标文件夹显示名/server_id；本地找不到、非邮件类（允许类型 1,2,3,4,5,12）、或与源
  文件夹相同都提前报错（退出 1）。目标文件夹不存在时错误提示
  `folder not found: <query>; run \`eas-cli sync\` to refresh local folders`。`move` 不要求本地
  SyncKey，但目标文件夹必须在本地表中（先 `sync` 刷新过文件夹表）。
- MoveItems 成功判据为响应 `Status==3` 且 `SrcMsgId` 匹配（实现内部处理），返回 `DstMsgId`；
  `Status != 3` 是可信失败，缺响应字段/`SrcMsgId` 不匹配属于响应校验失败（结果不确定，见上）。
- MoveItems 响应成功后立即本地原地 relocate（单事务）：更新 `folder_id`/`server_id`（保留正文/附件/
  `local_path`）；若目标文件夹已有相同 ServerId 行则合并（保留目标行、删源行）。`local_update` 只有
  `moved` | `merged`，合并时 `kept_message_id` 为目标行；本地更新失败见上（服务器可能已移动但本地
  未 relocate）。
- human：`moved message <local_id> (<src_server_id>) to <dest_name> [server_id=<dest_id>],
  dst_server_id=<dst>, local <moved|merged>`（合并时追加 ` (message <id>)`）。
- JSON：`{operation:"move", message_id, server_id, src_folder, src_folder_server_id,
  dest_folder, dest_folder_id, dest_folder_server_id, dst_server_id, local_update,
  kept_message_id}`。
- 已知限制：服务器 MoveItems 后不下发 Sync Delete/Add 事件（本地已即时更新）。

### `delete <TARGET> [--id] [-f/--folder <NAME>] [--permanent]`

- 需要源文件夹本地 SyncKey（先 `sync`）。
- 默认软删除：Sync `Commands.Delete`，`DeletesAsMoves=1` 移入已删除文件夹；`--permanent` 时
  `DeletesAsMoves=0` 永久删除。要求整体 Status=1、非空 SyncKey、Delete 项 Status=1。
- 成功后在同一 SQLite 事务中保存响应 SyncKey 并更新本地行（失败整体回滚）：永久删除直接删本地行
  （`local_update="deleted"`）；软删除优先把本地行 relocate 到已删除文件夹（按
  `<deleted_server_id>:<suffix>` 推导新 ServerId，`local_update="relocated"` +
  `new_server_id`），已有同 ServerId 则合并（`"merged"`），无法推导或源已在已删除文件夹则删本地行
  （`"deleted"`）。本地更新失败见上（服务器已生效时的处理）。
- human：`deleted message <local_id> (<server_id>) <to deleted items|permanently>`,
  有软删除新 id 时追加 `, new_server_id=...`，随后 `, local <relocated|merged|deleted>`
  （relocated/merged 时追加 ` (message <id>)`），最后 `, sync_key=...`。
- JSON：`{operation:"delete", message_id, server_id, permanent, new_server_id, local_update,
  local_message_id, sync_key, item_status}`。按当前 `DeleteOutput`/`format_delete_outcome` 实现，
  `local_message_id` 在 `relocated` 时为原消息 id、在 `merged` 时为保留的目标行 id、在 `deleted`
  时为 `null`（本地更新值仅这三种，无其他状态）。

## watch

`eas-cli watch [-f/--folder <NAME>]... [--all] [--heartbeat <SECONDS>] [--once]`

- 校验顺序：`heartbeat`（`60..=8000`，默认 60，越界退出 1，信息含 `60..=8000`）→ 配置/账号 →
  检查 DB 文件存在（否则 `no local mailbox data ... run eas-cli sync first`）→ 本地解析监听目标
  （默认收件箱按 type=2 解析，不硬编码 server_id 1；`-f` 可重复；`--all` 所有邮件类文件夹；
  `-f` 与 `--all` 互斥，clap 退出 2；按 server_id 去重）→ 解析凭据 → 联网。此阶段只用已有本地
  文件夹表；只有 Ping 有变化并进入 `sync` 时才先 FolderSync 刷新本地文件夹表。
- 行为：发 Ping 长轮询（请求 folder class `Email`）；Ping 超时设为 `heartbeat`+15s。
  - `Status=1` 无变化：`--once` 输出 `no_changes`（human `no changes`）并退出 0；循环模式继续。
  - `Status=2` 变化：对变化且被监听的 folder 逐个执行增量 `sync`（每个 sync 都会先做一次
    FolderSync）；未监听的 folder id 每个只警告一次并忽略；`--once` 在完成本轮同步后退出（若本轮
    实际同步的文件夹数为 0，则输出 `no_changes` 并退出 0）。
  - `Status=5` 心跳非法：返回协议错误（退出 5），消息含合法范围 `60..=8000`；若服务端返回建议值，
    才追加 `; server suggests HeartbeatInterval=<n>`（不保证总有该后缀）。
- 重试：Ping 为非幂等请求（不自动重试）；Ping 的 HTTP 5xx/协议错误直接失败（退出 5）；仅
  `Error::Network` 在循环模式下指数退避（初始 2s，翻倍封顶 30s，成功 Ping 重置）；`--once` 不重试。
  循环模式下，本轮**实际同步的文件夹数为 0**（`synced == 0`，包括 Status=2 但只有未监听/重复
  folder id 等）时短退避 1s，避免忙循环。
- 输出：
  - human：启动信息写 stderr（`watching N folder(s): name (id), ...; heartbeat=Ns`）；同步摘要写
    stdout（`name (id): adds=... updates=... deletes=... pages=... sync_key=...`，附加
    `(re-bootstrapped)`/`(hit max_pages)`）；无变化写 stdout `no changes`；进度写 stderr。
    `--quiet` 抑制上述 human 输出，但 `warning: ...` 仍写 stderr。
  - `--json`（NDJSON，stdout 每行一个对象并 flush）：
    - `{"event":"started","heartbeat":60,"folders":[{"server_id":"42","name":"收件箱"}]}`（在首次
      Ping 之前输出；首次 Ping 失败时 stdout 可能已有该行，脚本须同时检查退出码）
    - `{"event":"sync","folder_server_id":"42","summary":{FolderSyncSummary 字段}}`
    - `{"event":"no_changes"}`（仅 `--once` 且本轮无变化或 `synced == 0` 时）
    `--json` 下不输出进度；warning 仍写 stderr。
- 运行建议：tmux/后台进程；Unix Ctrl-C/SIGINT 退出码 130（SIGTERM 143）；Windows 上 `watch` 未
  安装全局控制台处理器，Ctrl-C/Ctrl-Break 采用平台默认控制台终止状态（不保证 130；Windows 无
  SIGTERM）。

## certs

`eas-cli certs <EMAIL>... [--refresh]`

- 联网命令：需要配置/账号并解析凭据、构造 Transport（即使缓存全命中也不实际发请求）。
- 流程：地址归一化（trim+小写去重）→（默认）查本地 `cert_cache` 并逐张校验 → 缺失地址合并成一次
  `ResolveRecipients`（GAL，每个地址一个 `<To>`）→ 校验通过的写入缓存（source=`gal`）→ 自身邮箱缺失
  且配置了 `[smime] pfx_path` 时尝试从 pfx 提取 signer 证书兜底（source=`pfx`，不写缓存；Windows
  未配置 pfx 时从当前用户证书库兜底，source=`windows_store`，不写缓存）。`--refresh` 跳过缓存直接
  查 GAL 并更新缓存。
- 证书校验：`not_before <= now < not_after`；EKU 含 `emailProtection`；KeyUsage 含
  `Key Encipherment` / `Key Agreement` / `Data Encipherment` 之一；证书内 email 与目标地址
  大小写不敏感一致；多张有效取 `not_after` 最晚（并列取 `not_before` 较晚，再按指纹字典序）。
- 缺失证书：仍打印所有请求地址的结果（human 或 JSON），随后返回错误 `no usable S/MIME
  certificate for: ...`，退出码 1（stdout 保留完整结果，stderr 报错）。
- human：每地址块：`email`、`subject`、`issuer`、`validity: <not_before> ~ <not_after>`、
  `source`、`fingerprint: SHA256 <hex>`；失败显示 `error: <reason>`。
- JSON 数组（每个请求地址一项）：成功 `{email, subject, issuer, not_before, not_after,
  fingerprint, source}`；失败 `{email, error}`。时间格式 ISO-8601 UTC 秒精度
  （如 `2026-12-22T08:00:00Z`）。`source`：缓存命中保留原 `cert_cache.source`（可能是 `manual`、
  `signed_mail` 等，不限于 `gal`/`pfx`；缺失时按 `gal`）；新查 GAL 为 `gal`；自身兜底为 `pfx` 或
  Windows 证书库的 `windows_store`。
- 证书元数据解析依赖 `openssl x509`（DER 先转 PEM，再以 `-inform PEM` 经 stdin 传入，不落临时文件；
  Windows 同样需要）。
- 详情见 `smime.md`。


## export

`eas-cli export <TARGET> [-f/--folder <NAME>] [--id] [-o/--output <PATH>] [--json]`

- 联网命令：需要配置/账号并解析凭据，经 `ItemOperations Fetch` 同时发送
  `BodyPreference{Type=4, TruncationSize=10000000, AllOrNone=0}` 与 `AirSync:MIMESupport=2`，
  取回服务器存储的完整原始 RFC822 MIME；不解密、不验签、不重建 MIME、不缓存原始 MIME 到 DB，
  不修改业务表。
- `TARGET`：规则同 `read`/`download`；默认收件箱 seq；`--id` 为布尔开关，在当前账号范围解析
  本地 message id 或 ServerId 唯一前缀并忽略 `-f`。
- 默认路径：`<数据目录>/eml/<safe_account>-<account_id>/<safe_server_id>.eml`；`safe_account`
  为入库时已 ASCII 小写规范化的 `account.email`，`safe_account`/`safe_server_id` 均按附件
  `sanitize_file_name` 同规则清洗；目录逐级校验/创建为私密目录（Unix 0700，Windows 当前用户
  私密 DACL）；已有文件不覆盖，按 `<safe_server_id>.eml`、`<safe_server_id>-2.eml`、
  `<safe_server_id>-3.eml`…（有上限，按平台/卷大小写与 Unicode 规范化规则判断碰撞）选择。
  `-o PATH` 指定目标文件：父目录自动创建，目录/symlink/junction/reparse point 报输入错误；
  已有文件原子替换。
- 原子发布：默认路径使用不覆盖原语，失败保留旧目标并清理临时文件；`-o` 使用原子替换，失败
  保留旧目标、不落半成品。临时文件创建即私密（Unix 0600/Windows 私密 DACL），失败清理。
- 协议校验：响应必须 `Body.Type=4`、`Data` 非空、`Truncated` 缺失或 0/false、
  `EstimatedDataSize` 为合法十进制且等于实际字节数；严格 UTF-8 解码，OPAQUE 原样保留，
  拒绝混合 `STR_I`/OPAQUE、重复 OPAQUE、Data 非文本子元素；否则协议错误退出 5。
- human：一行 `Exported <bytes> bytes to <path>`。JSON：仅含 `id`, `folder_id`,
  `folder_server_id`, `server_id`, `subject`（本地缓存值，NULL→`null`）, `path`（实际绝对路径）,
  `bytes`（实际文件字节数）, `body_type`（4）, `truncated`（false）。stdout/stderr/错误链
  不含原始 MIME 头/正文、服务器响应片段或凭据。
- 退出码：输入/文件/DB 1、clap 用法 2、认证 3、网络 4、协议 5。离线不可导出（需联网）。
