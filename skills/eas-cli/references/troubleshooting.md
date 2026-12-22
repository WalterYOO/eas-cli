# 错误处理、退出码与已知限制

## 输出通道

- 错误一律写 stderr，格式 `eas-cli: <category>: <message>`；类别：`configuration error`、
  `invalid input`、`authentication failed`、`network error`、`protocol error`、`database error`、
  `I/O error`、`WBXML error`。错误信息经脱敏，不包含密码/Authorization/私钥。
- 例外：clap 用法错误（退出 2）格式为 `error: ...` + `Usage: ...`，不是 `eas-cli: <category>: ...`；
  `send` 在 S/MIME 证书查找/校验失败等错误 stderr 中可能包含 Bcc/收件人地址，转发或保存前先脱敏。
- stderr 不只错误：进度、提示、警告也写 stderr（`read` 为 `eas-cli: warning: ...`；`watch` 为
  `warning: ...`/启动信息/进度；`sync` 进度；`login` 替换账号提示）。
- 出错时 stdout 通常为空，例外：
  1. `certs` 缺失证书时先把结果（含 `--json` 数组）打到 stdout，再 stderr 报错（退出码 1）。
  2. 流式 `watch --json` 在首次 Ping 前先输出 `{"event":"started",...}`；若首次 Ping 失败
     （如退出 4/5），stdout 已有 `started`。脚本必须同时检查退出码和已输出事件。
- human 模式 `sync` 的结果摘要与 `max_pages` 警告（`warning: reached max_pages...`）写 stdout；
  `--quiet` 会一并抑制；`--json` 看 `hit_max_pages` 字段。

## 退出码与处理建议

| 码 | 含义 | 常见原因 | agent 处理 |
| --- | --- | --- | --- |
| 0 | 成功 | 含部分降级（Fetch 失败但有本地内容、S/MIME 处理失败但有 error 字段） | 继续；检查 JSON 中 warning/error |
| 1 | 一般/配置/输入/数据库错误 | 未登录、配置缺失、非法 target、本地无数据、缺 SyncKey、heartbeat 越界、无收件人、缺证书 | 修正输入/先 `login`/先 `sync`；不要盲目重试 |
| 2 | 用法错误（clap） | 未知子命令、缺必填参数、冲突参数（`-f`+`--all`、`--body`+`--body-file`）、空 search query | 读 stderr 与 `--help` 修正命令 |
| 3 | 认证失败 | Keychain 无凭据、HTTP 401/403、Keychain 读取失败 | 提示用户 `login` 或检查 `EAS_PASSWORD`；不要打印密码 |
| 4 | 网络错误 | 连接失败、超时重试耗尽（幂等命令最多 4 次尝试） | 检查网络后重试；`send`/状态变更非幂等不会自动重试 |
| 5 | 协议/服务器错误 | HTTP 4xx 非 401/403、5xx、3xx 重定向、WBXML/Status 错误、Ping 5xx/非法心跳 | 读具体 Status；不要立即重试非幂等命令 |
| 130/143 | SIGINT/SIGTERM | `watch` Ctrl-C、交互登录按 Ctrl-C | 视为被用户中断 |

## 常见报错对照

### 配置与账号

- `configuration error: config file not found at <path>; run \`eas-cli login\` first`
  - 配置不存在。先 `eas-cli login ...`，或用 `--config PATH` 指向正确配置。
- `configuration error: not logged in: no account configured; run \`eas-cli login\` first`
  - 配置文件存在但缺少 `[account]` 或 email/server 为空。
- `invalid email address ...` / `invalid server ...`
  - `login` 前校验失败（退出 1，不写配置、不联网）。server 只接受裸主机名。
- `invalid heartbeat <n>: valid range is 60..=8000 seconds`
  - `watch --heartbeat` 越界；在读取配置/凭据前失败（退出 1）。
- `watch` 报 `no local mailbox data ... run \`eas-cli sync\` first`
  - 本地 DB 尚不存在或账号无数据；先 `sync`。`watch` 不创建 DB，也不联网取账号前先失败。
- 登录时 `stdin is not a terminal; use --password-stdin ...`
  - 非交互环境需通过 stdin 提供密码：`printf '%s\n' "$PW" | eas-cli login --email ... --server ... --password-stdin`
    （不要把密码直接写进命令行参数）。

### 本地缓存与目标解析

- `configuration error: no local mailbox data for <email>; run \`eas-cli sync\` first`
  - `list`/`search`/`read`/`show`/`attachments`/`download`/`mark`/`move`/`delete` 等找不到本地账号数据。
- `configuration error: no local SyncKey for folder "<name>" (server_id <id>); run \`eas-cli sync\` first`
  - `mark`/`delete` 需要源文件夹的本地 SyncKey；先对该文件夹 `sync`。
- `configuration error: folder not found: <query>; available folders: ... (run \`eas-cli sync\` to
  refresh folders)`
  - `-f`/目标文件夹不在本地文件夹表；先 `sync` 刷新文件夹表（`folders` 命令只查询服务器、**不**写
    本地表）。注意 `move` 的同类错误文案提示 `eas-cli folders`，实际应跑 `sync` 刷新本地表。
- `invalid input: invalid message target "abc": expected a sequence number ... or pass --id ...`
  `invalid input: invalid sequence number 0: sequence numbers start at 1 ...`
  - 默认按 seq 解析：非数字/0/负数报 `invalid input`（`invalid message target` / `invalid sequence
    number ...`）；越界（超过文件夹邮件数）报 `configuration error: message sequence <n> not found
    ... out of range`。均退出 1，不是 2。要按 id/ServerId 前缀定位，加 `--id`。
- `configuration error: message sequence <n> not found in folder "<name>" (server_id <id>): out of
  range (folder has <m> message(s))`
  - seq 超出文件夹范围；重新 `list`/`show` 或改用 `--id`。
- **`--id` 跨账号/全库解析**：同一 `HOME` 下所有账号共用同一个 SQLite 数据库（`--config` 只切换
  配置、不隔离 DB）；`--id` 的数字 id/ServerId 前缀全库解析且忽略 `-f`，可能解析到其他账号的
  邮件/文件夹。使用前先用当前账号的 `list --json`/`search --json`/`show --json` 确认归属；不要拿
  来源不明的缓存 id 直接做 `mark`/`move`/`delete`/`download`；必要时先核对 `whoami` 与目标邮件
  所在文件夹/账号。
- `configuration error: ambiguous message id prefix "<q>": matches <n> messages: ...; use a longer
  ServerId prefix or the local id`
  - `--id` 前缀不唯一；用更长的 ServerId 前缀或本地数字 id。
- `configuration error: message <id> has no attachments; run \`eas-cli sync\` if it was synced before
  attachments were known`
- `configuration error: attachment not found in message <id>: <ref>; run \`eas-cli attachments <id>\`
  to list available attachments`
  `configuration error: ambiguous attachment reference "<ref>" ...`
  - 用 `attachments` 查看附件 id / `file_reference`，或加长前缀。

### 下载

- `configuration error: invalid output path ...`（空、尾部 `/`、含 `..`、非 UTF-8）
- `configuration error: refusing to use attachment directory that is not a real directory (symlink or
  non-directory): <path>`
- `download` 成功但 `size_mismatch=true` / `Warning: attachment ... size mismatch`：元数据 size 与
  实际字节数不一致，文件已保存，不视为失败。
- 响应 0 字节且元数据无 size 也会给 warning（保存空文件）。
- **覆盖风险**：`-o` 指向已存在文件时会被覆盖（成功取回字节后先落盘再更新 DB；若随后 DB 更新
  失败，文件仍保持覆盖后的内容，仅本次新建的文件会被清理）；默认附件目录重下同一附件复用其
  `local_path` 时也会写回该文件（其他重名仍是 `-2`/`-3` 去重）。使用 `-o` 前确认目标不存在或
  已获用户覆盖授权。

### 发信

- `error: the following required arguments were not provided: <--body <TEXT>|--body-file <PATH>>`
  （退出 2）：必须给 `--subject` 且 `--body`/`--body-file` 二选一。
- `invalid input: at least one recipient (to/cc/bcc) is required`（退出 1）
- `invalid input: failed to read body file <path>: ...` / `failed to read attachment <path>: ...`
- `invalid input: --pfx-password-stdin cannot be combined with --body-file - (both read stdin)`
- `invalid input: missing or invalid S/MIME certificate(s): ...`（退出 1，不发送、不降级明文）
- **Bcc 泄露风险**：`send` 的收件人证书查找/校验失败等错误 stderr 可能包含 Bcc/收件人地址（即使
  外层标签是 `bcc recipient: <reason>`，`<reason>` 里也可能带完整地址）。不要直接转发原始 stderr
  或贴到共享位置；先脱敏，向用户汇报时避免复述 Bcc 地址。
- `configuration error: S/MIME signing requires a PKCS#12 identity: set [smime] pfx_path, pass --pfx
  PATH, or pass the pfx password via stdin`
- `configuration error: [smime] pfx_path is configured but environment variable <VAR> is not set/empty;
  export <VAR> or pass the pfx password via stdin`（解密路径会提示 `or unset pfx_path to use the
  macOS keychain (security cms)`）
- 附件文件名必须为合法 UTF-8；地址/主题/附件名含控制字符会被拒绝（退出 1）。

### 状态变更（mark/move/delete）失败与结果不确定

- 请求前校验失败 / 服务器明确拒绝（响应 Status 或校验失败）：本地邮件状态与 SyncKey 不变。
- 网络错误/超时/响应异常（结果不确定）：服务器状态未知；`mark`/`move`/`delete` 均非幂等且不自动
  重试，不要盲目重试；先 `sync` 或重新 `list`/`show` 确认。
- 服务器成功但本地 DB 更新失败：命令可能退出 1，但服务器已生效；`mark`/`delete` 先保存响应
  SyncKey 再更新消息，SyncKey 可能已推进而 `read`/本地行未更新；`move` 可能服务器已移动但本地未
  relocate。先 `sync`/核对，不要直接重复变更。

### 读信 Fetch 与 HTML

- Fetch 网络/协议失败或凭据 Auth 失败（但本地有内容）：stderr 出现 `eas-cli: warning: ...`，命令
  仍退出 0 并展示本地内容（JSON 中 `fetch_warning` / `html_fetch_warning`）。
- `... fetched body ... is truncated ... keeping partial content`：`truncated=true`，正文标记
  `partial`，不会标记 `full`，保留本地已有内容。
- `... is S/MIME encrypted; skipping body fetch ...` / `skipping HTML body fetch ...`：自动路径不请求
  加密邮件正文；这是预期行为，用 `read`/`smime show` 走 S/MIME 解密。
- `server returned body type N instead of HTML (2) ...`：服务器未返回 HTML，保留原 HTML 状态并
  warning。
- `read --html` 看起来内容很少或为空：可能是纯图片/无文字 HTML，转文本为空；用 `read --html`
  查看原始 HTML 本身（或 `read --json` 看 `body_html`/`html_state`）。
- 凭据解析失败（Auth）且本地**无**任何内容时仍返回错误（退出 3）。

### 目录/数据库

- `database error: database schema version <n> is newer than supported version 2`
  - 本地库来自更新版本，不要删除；升级 eas-cli。
- `schema` v1 旧库打开时自动迁移到 v2（新增 `body_html` / `html_state`），旧数据保留。
- `configuration error: cannot determine data directory (HOME unset?)`
  - 需设置 `HOME`（测试/演练用隔离 `HOME`）。

## 已知限制（agent 需要知道）

- **SaveInSentItems 不生效**：服务器实测忽略 `SaveInSentItems=1`，发出的信不会出现在「已发送」；
  不要靠 sync 已发送确认发送成功（发送成功的依据是 `send` 退出 0 / `sent: 1 message`）。
- **move 无 Sync 事件**：MoveItems 后服务器不会向源/目标文件夹下发 Sync 变更；客户端本地立即
  relocate。重新全量同步或在其他客户端查看前可能存在短暂不一致。
- **detached 签名验签**：EAS `Body` 不是原始签名 MIME 实体，`smime.p7s` 验签常返回
  `verification_failed`；不要把该状态当成签名内容可验证。
- **钥匙串授权框**：`security cms` 访问登录钥匙串身份可能弹框并等待（锁屏/无人值守会卡住）；
  自动化建议 `[smime] pfx_path` + 环境变量密码。
- **`certs` 仍需凭据/Transport**：全缓存命中时不发 GAL 请求，但仍需解析账号密码并构造 Transport。
- **`watch` 重试边界**：Ping 非幂等；HTTP 5xx/协议错误直接失败（退出 5），仅网络错误指数退避
  （2s→30s），`--once` 不重试；每个变化文件夹单独增量 sync（各自先做一次 FolderSync）。
- **HTML 转换**：简化 HTML→文本（去 script/style、实体解码、块级换行、表格分隔）；纯图片/仅
  `<img>` 且无文字的 HTML 可能转换结果为空。
- **S/MIME 解密明文不落库**：每次 `read`/`smime show` 重新解密；解密内容不写入 `message.body_text`。
- **配置项**：`[sync]` 默认 3 个月（`filter_type=6`）、`window_size=25`、`max_pages=40`；达到
  `max_pages` 时输出 `hit_max_pages` 警告（human 提示再跑一次 `sync`）。
- **`folders` 不更新本地表 / 默认收件箱不固定**：省略 `-f` 按文件夹类型 type=2 解析收件箱（`1` 只是
  常见 server_id 示例，不保证固定；不要硬编码 `-f 1`）。`sync` 每次先 FolderSync 刷新本地文件夹
  表；`watch` 校验监听目标只用已有本地表，检测到变化进入同步时才刷新；`folders` 只查询服务器、
  不写本地表。
- **`--quiet`**：仅 `sync` 与 `watch` 的 human 输出受影响（`--json` 仍输出；错误与警告仍写 stderr）。
  其他命令忽略 `--quiet`。
- **`send --dry-run`**：不联网、不取密码、不读 pfx/证书，但仍需有效配置与账号（否则退出 1）；
  也会读取正文文件与附件（文件错误会先失败）。不需要 pfx 密码/环境变量。
- **seq 漂移**：同步/标记/移动/删除后同一 seq 可能指向不同邮件；脚本请用 `--id`（注意跨账号）
  或在操作前立刻解析。
- **`--id` 跨账号**：同一 `HOME` 共享 DB，`--config` 不隔离；`--id` 全库跨账号解析且忽略 `-f`；
  使用前先用当前账号 `list`/`search`/`show` 确认归属，不要拿来源不明的缓存 id 直接变更/下载。
- **`read` 离线条件**：正文/HTML Fetch 与 S/MIME 附件 Fetch 独立；即使 `body_state=full`/
  `html_state=full`，缺本地可读 `smime.p7m`/`p7s` 仍可能解析凭据并 Fetch（失败降级 `unverified`、
  退出 0）；严格离线用 `show`/`list`/`search`/`attachments`。
- **S/MIME 证书错误与 Bcc**：`send` 证书查找/校验失败等错误 stderr 可能含 Bcc/收件人地址（外层
  `bcc recipient: <reason>` 的 `<reason>` 也可能带完整地址）；不要直接转发原始 stderr，先脱敏。
- **凭据与 Keychain 实现限制**：`login` 写 Keychain 时调用系统 `security`，密码会作为该子进程
  参数出现（当前实现限制）；agent 仍不得在命令行拼接密码或内联设置 pfx 密码环境变量。
- **状态变更失败**：网络超时/不确定不要盲目重试；服务器成功但本地更新失败时 SyncKey/服务器
  状态可能已变，先 `sync`/核对（详见上文“状态变更失败与结果不确定”）。
- **输出通道例外**：clap 退出 2 是 `error:` 格式；`watch --json` 可能先输出 `started` 再失败；
  human `sync` 摘要/`max_pages` 警告在 stdout 且被 `--quiet` 抑制。
- **认证与退出码**：`EAS_PASSWORD` 若为空串视为未设置（回退 Keychain）；不要把它当长期存储。
