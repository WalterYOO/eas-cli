# eas-cli 命令与输出参考

以源码（版本 0.1.1）为准。所有命令通用参数：`--config <PATH>`、`--json`、`-q/--quiet`。
`--quiet` 目前只在 `sync` 与 `watch` 中生效（抑制 human 输出；`--json` 仍输出；stderr 的错误/警告
仍输出，但 human `sync` 写在 stdout 的 `max_pages` 警告会被一并抑制）。

## 配置与本地数据

- 配置文件默认 `~/.config/eas-cli/config.toml`（0600）；`--config PATH` 覆盖。结构：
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
  ```
- 数据库默认 `~/Library/Application Support/eas-cli/eas.db`（表：`account`、`folder`、
  `sync_state`、`message`、`attachment`、`cert_cache`）；附件目录默认
  `~/Library/Application Support/eas-cli/attachments`。路径跟随 `HOME`；schema v1→v2 打开时自动
  迁移（新增 `body_html` / `html_state`）。
- 密码优先读环境变量 `EAS_PASSWORD`（非空才生效），否则读 macOS Keychain 通用密码
  （service `eas-cli`，account 邮箱）。
- **账号与 DB 共用**：同一 `HOME` 下所有账号共用同一个 `eas.db`；`--config PATH` 只切换配置/账号，
  不隔离 DB。`--id`（本地数字 message id 或 ServerId 唯一前缀）是**全库跨账号解析**且忽略 `-f`：
  使用前先用当前账号的 `list --json`/`search --json`/`show --json` 确认目标归属；不要拿来源不明
  的缓存 id 直接做 `mark`/`move`/`delete`/`download`；必要时先核对 `whoami` 与目标邮件所在文件夹/
  账号。
- **默认文件夹解析**：省略 `-f` 时按文件夹类型 type=2 解析收件箱（不硬编码 server_id；`1` 只是
  常见示例值，不保证固定）。`-f` 接受显示名、实际 server_id（以 `folders`/本地库为准）或类型名；
  `inbox`/`收件箱` 在无同名文件夹时映射到 type=2。不要硬编码 `-f 1` 当作收件箱。

## login / whoami / version

### `login --email <EMAIL> --server <HOSTNAME> [--password-stdin]`

- 联网：用 FolderSync 验证凭据；成功后把密码写入 Keychain（service `eas-cli`，account 邮箱），
  再原子保存配置（0600）。验证或 Keychain 写入失败不修改配置。
- 安全提示：实现写 Keychain 时调用系统 `security`，密码会作为该子进程的参数出现（当前实现限制）；
  用户输入仍应走 stdin/交互/Keychain，不要自行在命令行拼接密码。
- 密码来源：`--password-stdin` 读 stdin 第一行；否则要求 TTY 交互输入（不回显，支持
  Ctrl-C 恢复回显并以 130/143 退出）。非 TTY 又未用 `--password-stdin` 会报配置错误。
- 校验：email 必须是 `local@domain`（归一化为小写）；server 必须是裸主机名（拒绝 `https://`、端口、
  路径、查询串/userinfo、空白/控制字符）；密码不能为空/纯空白/含控制字符。
- 同一账号重复 login 保留合法 `device_id`；换成不同邮箱替换配置并生成新 `device_id`，旧 Keychain
  条目保留并在 stderr 提示。
- 输出：human `Logged in as <email> on <server> (device_id: ..., device_type: eascli)`；JSON
  `{email, server, device_id, device_type}`。

### `whoami`

- 仅本地配置，不联网；未配置/未登录退出 1。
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

`eas-cli list [-f/--folder <NAME>] [--unread] [-n/--limit <N>] [--search <TEXT>] [--id] [--reverse]`

- 离线；需本地 DB 与当前账号数据（先 `sync`）。默认收件箱（type=2 解析，不硬编码 server_id 1）。
  `list` 无目标位置参数（`list 1` 为 clap 用法错误，退出 2）。
- `--limit` 默认 20；`--unread` 仅未读；`--search TEXT` 对 subject/from/body 做子串过滤
  （`%`/`_`/`\` 按字面匹配，ASCII 大小写不敏感）；`--id` 在 human 表格额外显示本地 id 列；
  `--reverse` 按旧→新展示（`reversed` 时 `LIMIT` 取最旧的 N 条），但 seq 仍按由新到旧排名。
- human 表格列：`#`（seq）、可选 `id`、`日期`（本地时间 `%Y-%m-%d %H:%M`）、`发件人`、`主题`、
  `已读`（已读/未读）。
- JSON 数组，元素是 `SeqMessage`：`seq` + 平铺的 message 字段：
  `id`, `folder_id`, `server_id`, `subject`, `from_addr`, `to_addrs`, `cc_addrs`, `received_at`,
  `read`, `importance`, `message_class`, `body_text`, `body_state`, `html_state`,
  `has_attachments`, `smime`, `attachments`。**不含 `body_html`**。

## search

`eas-cli search <QUERY> [-f/--folder <NAME>] [--unread] [-n/--limit <N>]`

- 离线；本地 SQLite LIKE 子串匹配 subject/from/body_text（ASCII 大小写不敏感，`%`/`_`/`\` 转义）。
- `QUERY` 不能为空/纯空白（clap 用法错误，退出 2）。不给 `-f` 时跨当前账号全部本地文件夹。
- 排序 `received_at DESC, id DESC`；`-n/--limit` 默认 20。
- human 表格列：`id`、`文件夹`、`日期`、`发件人`、`主题`、`已读`；无结果输出 `no messages found`。
- JSON 数组元素：平铺的 message 字段（同上，**无 `seq`、无 `body_html`**）+ `folder_server_id`,
  `folder_name`。

## read

`eas-cli read [TARGET] [--id] [--latest [--reverse]] [-f/--folder <NAME>] [--fetch] [--html]`

- `TARGET`：默认 seq（文件夹内 1 = 最新）；非数字/0/负数报 `invalid input`；越界报
  `configuration error`（`message sequence N not found ...`）；均退出 1，不是 2。
  `--id` 时解析本地 message id 或 ServerId 唯一前缀（全库跨账号、忽略 `-f`；先确认归属当前账号）。
  `--latest` 取当前文件夹最新；`--reverse` 必须配 `--latest` 并取最旧。`--latest` 与
  `TARGET`/`--id` 冲突（退出 2）。
- 正文 Fetch（ItemOperations，幂等）：
  - 默认：`--fetch` 或 `body_state != full` 时 Fetch 纯文本；纯文本仍缺失/为空时自动 Fetch HTML
    （`BodyPreference Type=2`）并转可读文本回填 `body_text`（`html_fallback_used=true`）。
  - `--html`：`--fetch` 或 `html_state != full` 时 Fetch HTML 并缓存；不转换文本。
    `--html --fetch` 同时强制刷新纯文本与 HTML。
  - 已知 S/MIME 加密邮件：自动（非 `--fetch`）跳过正文/HTML Fetch，给 `fetch_warning` 并保留现状态。
  - Fetch 失败/截断/空 Data：保留本地内容并在 stderr 打 `eas-cli: warning: ...`，不失败（退出 0）；
    截断内容只标记 `partial`。
- 凭据与离线条件（两条独立路径）：
  1. 正文/HTML Fetch：仅在需要 Fetch（`--fetch`、`body_state != full` 或 `--html` 且 `html_state
     != full` 等）时解析密码并联网；Auth 失败但本地已有正文/HTML/S/MIME 附件内容时降级为
     warning 并展示本地内容（退出 0）。
  2. S/MIME 附件：检测到 `smime.p7m`/`smime.p7s`（或消息 `smime` 字段）时，若本地 `local_path`
     可读则不解析凭据、不联网；否则即使正文与 HTML 都已 `full`，也会解析凭据并尝试
     ItemOperations Fetch 附件。凭据解析失败或 Fetch 失败不失败退出：结果为
     `smime.status=unverified` 并带 `smime.error`，退出 0。
  因此不能仅凭 `body_state=full`/`html_state=full` 断定 `read` 完全离线；严格离线用
  `show`/`list`/`search`/`attachments`，或用 `read` 前确认 S/MIME 附件也已本地缓存。
- S/MIME：自动尝试解密/验签，结果放入 `smime` 字段并影响 human 输出；失败不使命令崩溃（详见
  `smime.md`）。
- human：头 `ID (ServerId)`、From、To、Cc、Subject、Date（本地 `%Y-%m-%d %H:%M:%S %:z`）、
  Attachments（数量+名称），S/MIME 状态行/警告/错误（如适用），空行后正文或 `(empty body)`；
  `--html` 时正文位置显示原始 HTML（无 HTML 时退回 S/MIME 正文或本地纯文本）。
- JSON（对象，message 字段平铺）：
  - 消息字段：`id`, `folder_id`, `server_id`, `subject`, `from_addr`, `to_addrs`, `cc_addrs`,
    `received_at`, `read`, `importance`, `message_class`, `body_text`, `body_state`, `html_state`,
    `has_attachments`, `attachments`。
  - 追加：`body_html`（无缓存为 `null`，key 始终存在）、`fetched`, `truncated`, `fetch_warning`,
    `html_fetched`, `html_truncated`, `html_fetch_warning`, `html_fallback_used`, `smime_hint`,
    `smime`（无 S/MIME 处理结果时为消息原值，通常 `null`；有结果为对象：`kind` = encrypted|signed，
    `status` = decrypted_and_verified|decrypted|verified|verification_failed|unverified，
    可选 `signer`（`subject`/`issuer`/`email`）、`body_text`、`warning`、`error`）。
- 常见报错：`configuration error: no local mailbox data ... run eas-cli sync first`；`invalid input:
  invalid message target ...` / `invalid input: invalid sequence number 0 ...`（非数字/0/负数）；
  `configuration error: message sequence N not found in folder ... (folder has N message(s))`
  （越界）；`configuration error: ambiguous message id prefix ...`（`--id` 前缀不唯一）。

## show

`eas-cli show [TARGET] [--id] [--latest [--reverse]] [-f/--folder <NAME>]`

- 纯本地（读 DB，不 Fetch、不联网、不取凭据、不输出正文）。目标解析同 `read`（`--id` 全库跨账号
  且忽略 `-f`，先确认归属当前账号）。
- human 逐行：`seq`, `id`, `server_id`, `folder_id`, `folder_name`, `folder_server_id`,
  `received_at`, `from_addr`, `to_addrs`, `cc_addrs`, `subject`, `read`, `importance`,
  `message_class`, `body_state`, `has_attachments`, `smime`, 可选 `smime_hint`, `attachments`
  （`-` 或数量 + 每项 `id/display_name/file_reference/size/is_inline/content_id/local_path`）。
- JSON 对象：`seq`, `id`, `folder_id`, `folder_name`, `folder_server_id`, `server_id`,
  `received_at`, `from_addr`, `to_addrs`, `cc_addrs`, `subject`, `read`, `importance`,
  `message_class`, `body_state`, `has_attachments`, `smime`, `smime_hint`, `attachments`。

## attachments

`eas-cli attachments <TARGET> [--id] [-f/--folder <NAME>]`

- 离线；目标解析同 `read`（`--id` 全库跨账号且忽略 `-f`，先确认归属当前账号）；不联网。
- human：空输出 `no attachments`；否则表格 `id / display_name / size / file_reference / local_path`。
- JSON：`StoredAttachment` 数组，元素 `id`, `display_name`, `file_reference`, `size`, `is_inline`,
  `content_id`, `local_path`（缺失字段为 `null`）。

## download

`eas-cli download <TARGET> <ATTACH_ID> [-o/--output <PATH>] [--id] [-f/--folder <NAME>]`

- 联网：解析凭据后用 ItemOperations Fetch（幂等）取 `FileReference`，base64 解码落盘，并更新 DB
  `attachment.local_path`。
- `<TARGET>` 解析同 `read`（`--id` 全库跨账号且忽略 `-f`）；`<ATTACH_ID>`：本地 attachment id
  （纯数字优先匹配）或 `file_reference` 精确/唯一前缀；找不到或前缀不唯一会列出候选。
  文档里的尖括号是占位说明：实际命令写附件 id（如 `17`）或加引号的 `file_reference` 前缀，
  不要直接输入 `<...>`（shell 会当作重定向）。
- 目标路径：给 `-o` 时写到该路径（自动创建父目录；拒绝空、尾部 `/`、含 `..`、非 UTF-8）；否则写
  `attachments_dir/<safe_server_id>/<sanitize_file_name(display_name)>`：控制字符/`/`/`\` 替换
  `_`，去首尾空白和点，`..`→`_`，空则 `attachment`，限制长度；重名追加 `-2`、`-3`…；重下同一
  附件复用其 `local_path`。临时文件 + rename 原子写；目录不允许是 symlink/普通文件。
- Fetch/解析/路径校验失败不写文件、不改 DB；成功后先落盘再更新 DB。**覆盖风险**：`-o` 指向已
  存在文件时会覆盖；若随后 DB 更新失败，仅本次新建的文件会被清理，已存在的 `-o` 目标保留新
  内容；默认目录重下同一附件复用 `local_path` 时也会写回该文件。使用 `-o` 前确认目标不存在或
  已获用户覆盖授权。响应字节数与元数据 `size` 不一致不失败，给 `size_mismatch=true` 与 warning。
- human：`Saved: <path>`、`Bytes: <n>`，有 warning 时 `Warning: ...`。
- JSON：`path`, `bytes`, `size_mismatch`, `warning`，以及平铺的 attachment 字段
  （`id`, `display_name`, `file_reference`, `size`, `is_inline`, `content_id`, `local_path`）。

## send

`eas-cli send --subject <TEXT> (--body <TEXT> | --body-file <PATH>) [--to ADDR]... [--cc ADDR]...
[--bcc ADDR]... [--html] [--attach PATH]... [--dry-run] [--no-save-sent]
[--sign] [--encrypt] [--pfx PATH] [--pfx-password-stdin]`

- 参数规则：`--subject` 必填；`--body` 与 `--body-file` 二选一且必填（clap 组，缺失/同给退出 2）；
  `--body-file -` 读 stdin，且不能与 `--pfx-password-stdin` 同用（退出 1）。收件人
  `--to`/`--cc`/`--bcc` 可重复、可用逗号分隔；三者合计至少一个（MIME 校验，退出 1）。地址不得含
  空白/控制字符/`<>,`，须形如 `local@domain`。主题/附件名不能含 CR/LF/NUL 等控制字符。
- 正文：默认 `text/plain; charset=utf-8`；`--html` 为 `text/html; charset=utf-8`。有 `--attach`
  时为 `multipart/mixed`，附件 base64、`Content-Disposition: attachment`，Content-Type 按扩展名推断
  （未知 `application/octet-stream`，如 `pdf`/`png`/`docx` 等）。中文主题与文件名做 RFC 2047 编码。
- 头：From（当前账号）、To（非空才写）、Cc（非空才写）、Bcc（非空才写，供服务器路由）、Subject、
  Date、Message-ID、MIME-Version。**Bcc 地址只出现在提交给服务器的 raw MIME；成功输出
  （human/JSON）与 `--dry-run` 摘要不展示地址**（证书查找/校验失败等错误 stderr 可能包含 Bcc/
  收件人地址，见 `smime.md`；转发前先脱敏）。
- `--dry-run`：仍需 config + account、能读 body/附件；不联网、不取账号密码、不读 pfx/证书，不查
  证书。输出 MIME 头摘要 + 附件名列表 + MIME 字节数；S/MIME 模式还会输出 `Mode:` 与外层头（空
  payload）。耗时/Message-ID 每次不同。
- 真实发送：非幂等，只发一次不重试；HTTP 200 为成功。`--no-save-sent` 不加
  `SaveInSentItems=1`（默认加，但本服务器实测不生效）。
- S/MIME：`--sign` 仅签名（opaque `application/pkcs7-mime; smime-type=signed-data`，文件名
  `smime.p7s`）；`--encrypt` 仅加密（`enveloped-data`，文件名 `smime.p7m`，AES-128-CBC）；两者同用
  为先签名后加密；都不给时用 `[smime] default_mode`（默认 plain）。详情见 `smime.md`。
- human：dry-run 首行 `dry run: MIME built, not sent`，随后 `Mode:`（非 plain 时）、头、附件、
  `MIME size: N bytes`。真实发送输出 `sent: 1 message (to N recipients)`。
- JSON：`sent`, `dry_run`, `to`, `cc`, `bcc_count`, `subject`, `attachments`（仅文件名数组）；
  非 plain 时有 `mode`（`sign`/`encrypt`/`sign_encrypt`）；`--dry-run` 时另有 `headers`
  （`[{name, value}]`，`Bcc` 值为 `(N recipients)`）与 `mime_bytes`（数值）。真实发送不含
  `headers`/`mime_bytes`。

## mark / move / delete

三者都先做本地校验（目标/文件夹/本地 SyncKey/请求编码），再取凭据联网；网络请求均为非幂等、不重试。
`--id` 全库跨账号且忽略 `-f`，变更前先确认目标属于当前账号。
本地状态变化分三类：
1. 请求前校验失败 / 服务器明确拒绝（响应 Status 或校验失败）：本地邮件状态与 SyncKey 不变。
2. 网络错误/超时/响应异常（结果不确定）：服务器状态未知；不要盲目重试，先 `sync` 或重新
   `list`/`show` 确认。
3. 服务器成功但本地 DB 更新失败：命令可能退出 1，但服务器已生效；`mark`/`delete` 先保存响应
   SyncKey 再更新消息，所以 SyncKey 可能已推进而 `read`/本地行未更新（`move` 可能服务器已移动但
   本地未 relocate）。先 `sync`/核对，不要直接重复变更。

### `mark <TARGET> <--read|--unread> [--id] [-f/--folder <NAME>]`

- 需要源文件夹本地 SyncKey（先 `sync`）。`--read`/`--unread` 必须二选一。
- 发送 Sync `Commands.Change{Email.Read}`；要求整体 Status=1、非空 SyncKey、目标 Change 项 Status=1。
- 成功后先保存响应 SyncKey 再更新本地 `read`（若本地更新失败见上：服务器已生效、SyncKey 可能
  已推进）。
- human：`marked message <local_id> (<server_id>) as read|unread, sync_key=...`。
- JSON：`{operation:"mark", message_id, server_id, read, sync_key, item_status}`。

### `move <TARGET> <FOLDER> [--id] [-f/--folder <NAME>]`

- `<FOLDER>` 为目标文件夹显示名/server_id；本地找不到、非邮件类（允许类型 1,2,3,4,5,12）、或与源
  文件夹相同都提前报错（退出 1）。`move` 不要求本地 SyncKey，但目标文件夹必须在本地表中（先
  `sync` 刷新过文件夹表）。
- MoveItems 成功判据为响应 `Status==3` 且 `SrcMsgId` 匹配（实现内部处理），返回 `DstMsgId`。
- MoveItems 响应成功后立即本地原地 relocate：更新 `folder_id`/`server_id`（保留正文/附件/
  `local_path`）；若目标文件夹已有相同 ServerId 行则合并（保留目标行、删源行）。`local_update` 为
  `moved` | `merged` | `not_found`，合并时 `kept_message_id` 为目标行；本地更新失败见上（服务器
  可能已移动但本地未 relocate）。
- human：`moved message <local_id> (<src_server_id>) to <dest_name> [server_id=<dest_id>],
  dst_server_id=<dst>, local <moved|merged|not_found>`（合并时追加 ` (message <id>)`）。
- JSON：`{operation:"move", message_id, server_id, src_folder, src_folder_server_id,
  dest_folder, dest_folder_id, dest_folder_server_id, dst_server_id, local_update,
  kept_message_id}`。
- 已知限制：服务器 MoveItems 后不下发 Sync Delete/Add 事件（本地已即时更新）。

### `delete <TARGET> [--id] [-f/--folder <NAME>] [--permanent]`

- 需要源文件夹本地 SyncKey（先 `sync`）。
- 默认软删除：Sync `Commands.Delete`，`DeletesAsMoves=1` 移入已删除文件夹；`--permanent` 时
  `DeletesAsMoves=0` 永久删除。要求整体 Status=1、非空 SyncKey、Delete 项 Status=1。
- 成功后先保存响应 SyncKey，再更新本地行：永久删除直接删本地行（`local_update="deleted"`）；软删除
  优先把本地行 relocate 到已删除文件夹（按 `<deleted_server_id>:<suffix>` 推导新 ServerId，
  `local_update="relocated"` + `new_server_id`），已有同 ServerId 则合并（`"merged"`），无法推导或
  源已在已删除文件夹则删本地行（`"deleted"`）。本地更新失败见上（服务器已生效、SyncKey 可能已
  推进）。
- human：`deleted message <local_id> (<server_id>) <to deleted items|permanently>`,
  有软删除新 id 时追加 `, new_server_id=...`，随后 `, local <relocated|merged|deleted|not_found>`
  （relocated/merged 时追加 ` (message <id>)`），最后 `, sync_key=...`。
- JSON：`{operation:"delete", message_id, server_id, permanent, new_server_id, local_update,
  local_message_id, sync_key, item_status}`。

## watch

`eas-cli watch [-f/--folder <NAME>]... [--all] [--heartbeat <SECONDS>] [--once]`

- 校验顺序：`heartbeat`（`60..=8000`，默认 60，越界退出 1，信息含 `60..=8000`）→ 配置/账号 →
  检查 DB 文件存在（否则 `no local mailbox data ... run eas-cli sync first`）→ 本地解析监听目标
  （默认收件箱按 type=2 解析，不硬编码 server_id 1；`-f` 可重复；`--all` 所有邮件类文件夹；
  `-f` 与 `--all` 互斥，clap 退出 2；按 server_id 去重）→ 解析凭据 → 联网。此阶段只用已有本地
  文件夹表；只有 Ping 有变化并进入 `sync` 时才先 FolderSync 刷新本地文件夹表。
- 行为：发 Ping 长轮询（请求 folder class `Email`）；Ping 超时设为 `heartbeat+15s`。
  - `Status=1` 无变化：`--once` 输出 `no_changes` 并退出；循环模式继续。
  - `Status=2` 变化：对变化且被监听的 folder 逐个执行增量 `sync`（每个 sync 都会先做一次
    FolderSync）；未监听的 folder id 每个只警告一次并忽略；`--once` 完成后退出。
  - `Status=5` 心跳非法：返回协议错误（退出 5），消息含合法范围与服务端建议值。
- 重试：Ping 为非幂等请求（不自动重试）；Ping 的 HTTP 5xx/协议错误直接失败（退出 5）；仅
  `Error::Network` 在循环模式下指数退避（初始 2s，翻倍封顶 30s，成功 Ping 重置）；`--once` 不重试。
  监听集合为空但收到 Status=2 时循环模式短退避 1s。
- 输出：
  - human：启动信息写 stderr（`watching N folder(s): name (id), ...; heartbeat=Ns`）；同步摘要写
    stdout（`name (id): adds=... updates=... deletes=... pages=... sync_key=...`，附加
    `(re-bootstrapped)`/`(hit max_pages)`）；无变化写 stdout `no changes`；进度写 stderr。
    `--quiet` 抑制上述 human 输出，但 `warning: ...` 仍写 stderr。
  - `--json`（NDJSON，stdout 每行一个对象并 flush）：
    - `{"event":"started","heartbeat":60,"folders":[{"server_id":"42","name":"收件箱"}]}`（在首次
      Ping 之前输出；首次 Ping 失败时 stdout 可能已有该行，脚本须同时检查退出码）
    - `{"event":"sync","folder_server_id":"42","summary":{FolderSyncSummary 字段}}`
    - `{"event":"no_changes"}`（仅 `--once` 且本轮无实际同步/无变化时）
    `--json` 下不输出进度；warning 仍写 stderr。
- 运行建议：tmux/后台进程；Ctrl-C 结束（SIGINT，退出码 130）。

## certs

`eas-cli certs <EMAIL>... [--refresh]`

- 联网命令：需要配置/账号并解析凭据、构造 Transport（即使缓存全命中也不实际发请求）。
- 流程：地址归一化（trim+小写去重）→（默认）查本地 `cert_cache` 并逐张校验 → 缺失地址合并成一次
  `ResolveRecipients`（GAL，每个地址一个 `<To>`）→ 校验通过的写入缓存（source=`gal`）→ 自身邮箱缺失
  且配置了 `[smime] pfx_path` 时尝试从 pfx 提取 signer 证书兜底（source=`pfx`，不写缓存）。
  `--refresh` 跳过缓存直接查 GAL 并更新缓存。
- 证书校验：`not_before <= now < not_after`；EKU 含 `emailProtection`；KeyUsage 含
  `Key Encipherment` / `Key Agreement` / `Data Encipherment` 之一；证书内 email 与目标地址
  大小写不敏感一致；多张有效取 `not_after` 最晚（并列取 `not_before` 较晚，再按指纹字典序）。
- 缺失证书：仍打印所有请求地址的结果（human 或 JSON），随后返回错误 `no usable S/MIME
  certificate for: ...`，退出码 1（stdout 保留完整结果，stderr 报错）。
- human：每地址块：`email`、`subject`、`issuer`、`validity: <not_before> ~ <not_after>`、
  `source`、`fingerprint: SHA256 <hex>`；失败显示 `error: <reason>`。
- JSON 数组（每个请求地址一项）：成功 `{email, subject, issuer, not_before, not_after,
  fingerprint, source}`；失败 `{email, error}`。时间格式 ISO-8601 UTC 秒精度
  （如 `2026-12-22T08:00:00Z`）。`source` 为 `gal` 或 `pfx`。
- 详情见 `smime.md`。
