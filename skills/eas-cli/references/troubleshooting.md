# 错误处理、退出码与已知限制

## 输出通道

- 错误一律写 stderr，格式 `eas-cli: <category>: <message>`；类别：`configuration error`、
  `invalid input`、`authentication failed`、`network error`、`protocol error`、`database error`、
  `I/O error`、`WBXML error`。错误信息经脱敏，不包含密码/Authorization/私钥。
- 例外：clap 用法错误（退出 2）格式为 `error: ...`，**可能**附 `Usage: ...`（不保证总有，
  例如 `search ' '` 可能只有 `error:` 与帮助提示），不是 `eas-cli: <category>: ...`。
- `send` 的证书查找/校验相关错误会把**隐藏 Bcc**（Bcc 中不在 To/Cc/From 可见收件人之列的地址）
  替换为 `[redacted]`，包括可见收件人原因文本、GAL 直接错误、自身证书兜底错误等；成功输出、
  `--dry-run`、MIME 摘要与 JSON 只显示 Bcc 数量。可见收件人的地址/原因仍可能正常显示在 stderr；
  汇报时按需最小化地址，不要复述隐藏 Bcc。
- stderr 不只错误：进度、提示、警告也写 stderr（`read`/`send`/`certs` 等为 `eas-cli: warning: ...`；
  `watch` 为 `warning: ...`/启动信息/进度；`sync` 进度；`login` 替换账号提示 `eas-cli: note: ...`）。
- 出错时 stdout 通常为空，例外：
  1. `certs` 缺失证书时先把结果（含 `--json` 数组）打到 stdout，再 stderr 报错（退出码 1）。
  2. 流式 `watch --json` 在首次 Ping 前先输出 `{"event":"started",...}`；若首次 Ping 失败
     （如退出 4/5），stdout 已有 `started`。脚本必须同时检查退出码和已输出事件。
- human 模式 `sync` 的结果摘要与 `max_pages` 警告（`warning: reached max_pages...`）写 stdout；
  `--quiet` 会一并抑制这两类输出；`--json` 看 `hit_max_pages` 字段。

## 退出码与处理建议

| 码 | 含义 | 常见原因 | agent 处理 |
| --- | --- | --- | --- |
| 0 | 成功 | 含部分降级（正文/HTML Fetch 失败——含 Fetch 期间 HTTP 401/403，无论本地有无内容——或凭据解析 Auth 失败但本地有可展示内容：warning + 退出 0；正文阶段通过后 S/MIME 附件失败——含凭据解析、Fetch（含 Fetch 期间 401/403）与身份复查错误——返回 `unverified` + `error`；`--once` 无变化） | 继续；检查 JSON 中 warning/error/`smime` |
| 1 | 一般/配置/输入/数据库/I/O 错误 | 未登录、配置缺失、非法 target、本地无数据、缺 SyncKey、身份复查失败（目标解析/正文阶段、`download`）、heartbeat 越界、无收件人、缺证书、`--pfx-password-stdin` 与 `--body-file -` 同用（`invalid input`） | 修正输入/先 `login`/先 `sync`；不要盲目重试 |
| 2 | 用法错误（clap） | 未知子命令、缺必填参数、冲突参数（`-f`+`--all`、`--body`+`--body-file`）、空 search query | 读 stderr 与 `--help` 修正命令 |
| 3 | 认证失败 | `EAS_PASSWORD` 未设且系统凭据库无凭据或读取失败（macOS Keychain / Windows Credential Manager；Linux/其他非 Windows 非 macOS 无可用系统凭据库，需 `EAS_PASSWORD`）、HTTP 401/403（`read`/`smime show` 正文 Fetch 期间除外，见下） | 提示用户 `login` 或检查 `EAS_PASSWORD`；不要打印密码 |
| 4 | 网络错误 | 连接失败、超时重试耗尽（幂等命令最多 4 次尝试） | 检查网络后重试；`send`/状态变更非幂等不会自动重试；`watch` 循环对 Ping 网络错误会退避重试 |
| 5 | 协议/服务器错误 | HTTP 4xx 非 401/403、5xx、3xx 重定向、WBXML/Status 错误、响应校验失败、Ping 5xx/非法心跳 | 读具体 Status；不要立即重试非幂等命令 |
| 130/143 | 信号中断（Unix） | SIGINT（130）/SIGTERM（143）：`watch`、交互登录等 | 视为被用户中断 |
| 130 | 信号中断（Windows，仅交互式登录密码读取） | 交互式 `login` 读取密码期间 Ctrl-C / Ctrl-Break 恢复回显并退出 130（无 SIGTERM） | 视为被用户中断；`watch` 等其他命令见下 |

- Windows 信号例外：只有交互式 `login` 的密码读取（`read_secret_interactive`）注册了
  `SetConsoleCtrlHandler`；`watch` 等其他命令未安装全局控制台处理器，Ctrl-C 等中断采用平台默认
  控制台终止状态（不保证 130），且 Windows 无 SIGTERM。

- 退出码 3 的例外：`read`/`smime show` 正文/HTML Fetch 期间的 HTTP 401/403 被 Fetch 捕获并降级为
  warning + 退出 0（`fetch_warning`/`html_fetch_warning`）；S/MIME 附件阶段的凭据解析/Fetch 失败
  （含 Fetch 期间 401/403）在正文阶段通过后降级为 `smime.status=unverified` + `error`、退出 0；
  凭据解析阶段的 Auth 失败在本地有可展示内容时 warning + 退出 0，本地无可展示内容时仍退出 3。
  一般命令的 HTTP 401/403 仍退出 3。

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
- `watch` 报 `no local mailbox data ... run \`eas-cli sync\` first` 或
  `no mail folders found for <email>; run \`eas-cli sync\` first`
  - 本地 DB 尚不存在、账号无数据或没有邮件文件夹；先 `sync`。`watch` 不创建 DB，也不联网取账号前先失败。
- 登录时 `stdin is not a terminal; use --password-stdin ...`
  - 非交互环境需通过 stdin 提供密码：`printf '%s\n' "$PW" | eas-cli login --email ... --server ... --password-stdin`
    （不要把密码直接写进命令行参数）。`login` 写系统凭据库：macOS Keychain 通用密码项
    （service `eas-cli`、account 邮箱，原生 Security framework），Windows Credential Manager 通用凭据
    （TargetName `eas-cli:<email>`）；Linux/其他非 Windows 非 macOS 无可用系统凭据库，`login` 写入失败
    （提示仅 macOS 可用）；也可用 `EAS_PASSWORD` 临时覆盖（空串视为未设置）。
- 配置文件路径与优先级：
  - macOS/Linux（Linux 仅有限支持）：`~/.config/eas-cli/config.toml`；Windows canonical：`%APPDATA%\eas-cli\config.toml`，
    并兼容 `%USERPROFILE%\.config\eas-cli\config.toml`；`--config PATH` 始终优先。
  - 两种 Windows 路径同时存在时用 canonical，并在 stderr 警告
    `eas-cli: warning: both <canonical> and <legacy> exist; using <canonical> (legacy config path ignored)`。
  - `configuration error: cannot determine config directory; pass --config PATH or set APPDATA/USERPROFILE`（Windows）
    / `configuration error: cannot determine home directory; pass --config PATH or set HOME`（非 Windows）。

### 本地缓存与目标解析

- `configuration error: no local mailbox data for <email>; run \`eas-cli sync\` first`
  - `list`/`search`/`read`/`show`/`attachments`/`download`/`export`/`mark`/`move`/`delete` 以及
    `draft ...`/`smime show`/`send --reply-to`/`draft new --reply-to` 等等找不到本地账号
    数据时都会在进入网络阶段前因 `configuration error` 退出 1；本地数据缺失只是提前失败，不改变
    命令本身是否联网（`download`/`mark`/`move`/`delete` 等仍是联网命令）。
  - 本地邮件命令中完全不联网的包括 `list`/`search`/`show`/`attachments`，以及 `send --dry-run`、
    `send --eml --dry-run`、`reply --dry-run`、`send --reply-to ... --dry-run`、`draft send --dry-run`、
    `draft delete --local` 等离线路径（`read` 可在满足条件时纯本地）；`whoami`/`version` 不联网且不依赖 DB。
    需要本地 DB 的离线路径（`list`/`search`/`show`/`attachments`、`reply`/`send --reply-to`/`draft send`
    的 dry-run、`draft delete --local`）会打开 DB，可能创建父目录/数据库并初始化或迁移 schema：配置有效
    但无本地数据时会先建 DB 再因无当前账号数据退出 1；无配置时在配置加载阶段退出 1，不建 DB。
    `send --dry-run`、`send --eml --dry-run` 不打开 DB；`draft import` 的文件/From 校验失败也在打开 DB 之前。
- `configuration error: no local SyncKey for folder "<name>" (server_id <id>); run \`eas-cli sync\` first`
  - `mark`/`delete` 需要源文件夹的本地 SyncKey；先对该文件夹 `sync`。
- `configuration error: folder not found: <query>; available folders: ... (run \`eas-cli sync\` to
  refresh folders)`
  - `-f` 或 `folders` 解析找不到本地文件夹；先 `sync` 刷新文件夹表（`folders` 命令只查询服务器、
    **不**写本地表）。
- `configuration error: folder not found: <dest_ref>; run \`eas-cli sync\` to refresh local folders`
  - `move` 的目标文件夹不在本地表；先 `sync`（该提示已直接要求 `sync`，不再提示 `folders`）。
- `invalid input: invalid message target "abc": expected a sequence number ... or pass --id ...`
  `invalid input: invalid sequence number 0: sequence numbers start at 1 ...`
  - 默认按 seq 解析：非数字/0/负数报 `invalid input`（`invalid message target` / `invalid sequence
    number ...`）；越界（超过文件夹邮件数）报 `configuration error: message sequence <n> not found
    ... out of range`。均退出 1，不是 2。要按 id/ServerId 前缀定位，加 `--id`。
- `configuration error: message sequence <n> not found in folder "<name>" (server_id <id>): out of
  range (folder has <m> message(s))`
  - seq 超出文件夹范围；重新 `list`/`show` 或改用 `--id`。
- **`--id` 按当前账号范围解析**：`--id` 只在当前账号的文件夹/消息内匹配本地数字 id 或 ServerId
  唯一前缀，仍忽略 `-f`，但不会解析到其他账号；其他账号的消息视为未找到。同一数据目录下所有账号
  仍共用同一个 SQLite 数据库（`--config` 只切换配置、不隔离 DB），因此切换账号后本地数字 id 的
  语义要结合当前账号确认。拿不准归属时先用当前账号的 `list --json`/`search --json`/`show --json`
  核对；`show --id` 本身也在当前账号范围解析。
- `configuration error: ambiguous message id prefix "<q>": matches <n> messages: ...; use a longer
  ServerId prefix or the local id`
  - `--id` 前缀不唯一；用更长的 ServerId 前缀或本地数字 id。
- `configuration error: message <id> has no attachments; run \`eas-cli sync\` if it was synced before
  attachments were known`
- `configuration error: attachment not found in message <id>: <query>; run \`eas-cli attachments --id <id>\`
  to list available attachments`
  - 找不到附件时**不会列候选**。`attachments` 的 id 位置参数按 seq 解析，所以提示必须带 `--id`
    才能列出该本地邮件 id 的附件；先核对当前账号归属。
- `configuration error: ambiguous attachment reference "<query>" in message <id>: matches <n>
  attachments: id=... file_reference=...; ...; use a longer file_reference prefix or the local
  attachment id`
  - 只有精确匹配或前缀匹配不唯一时才列候选（最多 8 项，超过时追加 `, ...`）。纯数字引用先尝试
    本地 attachment id，再尝试精确/前缀 `file_reference`；用更长的 `file_reference` 前缀或本地 id。
- 身份复查错误（`download`、`read`、`smime show` 在解析后、Fetch 前后、本地读取/写入前后做精确
  消息/附件身份校验；若期间消息被删除、移动或 id 被复用会失败）——按阶段归类：
  - 目标解析阶段、`read`/`smime show` 的正文/HTML 阶段，以及 `download` 的附件身份复查：顶层报错
    `configuration error`，退出 1；
  - `read`/`smime show` 的正文阶段通过后进入 S/MIME 附件处理时的身份复查错误：被捕获为
    `SmimeResult::error_result`，JSON 为 `smime.status=unverified`、`smime.error=configuration error: ...`，
    human 输出 `S/MIME error: configuration error: ...`，命令仍退出 0；
  - 实际错误文本：
    - `configuration error: message <id> no longer exists or has changed locally; run \`eas-cli sync\` and retry`
    - `configuration error: attachment <id> in message <mid> no longer exists or has changed locally; run \`eas-cli sync\` and retry`（S/MIME 附件阶段，被捕获为 `smime.error`）
    - `configuration error: attachment <id> is no longer available in message <mid>; run \`eas-cli sync\` and retry`（`download`）
  - 先 `sync` 再重试，不要绕过身份检查或拿旧 id 重复变更/下载。

### 下载

- `-o/--output` 路径校验（均在 Fetch 前失败，退出 1）：
  `configuration error: invalid output path: <path>`（无文件名，如 `/`、`..`）、
  `configuration error: invalid output path (must not end with a path separator): <path>`（尾部 `/`，
  Windows 尾部 `\` 同拒）、`configuration error: invalid output path (must not contain '..'): <path>`、
  `configuration error: output path is not valid UTF-8: <path>`；空 `-o`（`-o ''`）由 clap 作为用法
  错误拒绝（`error: a value is required for '--output <PATH>' but none was supplied`，退出 2）
- `configuration error: refusing to use attachment directory that is not a real directory (symlink,
  junction, reparse point, or non-directory): <path>`
  - 该检查适用于**默认附件目录** `attachments_dir`、其 server_id 子目录，以及显式 `-o` 的父目录；
    Windows 上还会检查已存在的祖先目录。已存在目录在联网 Fetch 前校验，缺失目录在取回字节后
    创建并复查。已存在目标文件本身不做该检查（覆盖前先备份）；使用 `-o` 前仍应确认父目录和已存在
    目标可信且在用户授权范围内。
- 默认重下同一附件时，只有在候选默认路径与当前 `local_path` 相同（通常此前就是按默认路径下载）
  才复用该路径；此前用 `-o` 指到默认目录之外的 `local_path` 不保证在下次默认下载时复用。其他
  兄弟附件的 `local_path` 与大小写不敏感冲突会走 `-2`/`-3` 去重。
- `download` 成功但 `size_mismatch=true` / `Warning: attachment ... size mismatch`：元数据 size 与
  实际字节数不一致，文件已保存，不视为失败。
- 响应 0 字节且元数据无 size 也会给 warning（保存空文件）。
- **覆盖与失败回滚**：`-o` 指向已存在文件时仍会覆盖；默认路径与覆盖/回滚在锁内串行化（Unix 为
  进程内互斥 + 父目录 `flock`，可同机跨进程；非 Unix 仅进程内互斥，不提供跨进程保证）。成功取回
  字节后，目标已存在则先备份，再原子写入（`create_new` 临时文件 + fsync + 替换），最后更新 DB
  `local_path`：
  - DB 更新失败时，仅当当前文件仍是本次写入内容才恢复备份；若已被其他写入改变，则保留当前文件与
    备份并报错；备份缺失时不会先删除当前文件（保留现状并报错）。
  - 本次新建的文件仅在内容仍是本次写入时清理；若已被改变则保留并报错。
  - DB 成功但删除备份失败也会报错（`local_path` 已记录且文件已写入，备份仍在）。
  使用 `-o` 前确认目标不存在或已获用户覆盖授权。

### 发信

- `error: the following required arguments were not provided: <--body <TEXT>|--body-file <PATH>>`
  （退出 2）：必须给 `--subject` 且 `--body`/`--body-file` 二选一。
- `invalid input: at least one recipient (to/cc/bcc) is required`（退出 1）
- `invalid input: failed to read body file <path>: ...` / `failed to read attachment <path>: ...`
- `invalid input: --pfx-password-stdin cannot be combined with --body-file - (both read stdin)`
  （退出 1，`invalid input`，不是 clap 退出 2）
- `invalid input: missing or invalid S/MIME certificate(s): ...`（退出 1，不发送、不降级明文）。
  隐藏 Bcc 地址已替换为 `[redacted]`（含可见收件人原因与 GAL 直接错误）；可见收件人地址/原因
  仍可能显示。
- `configuration error: S/MIME signing requires a PKCS#12 identity: set [smime] pfx_path, pass --pfx
  PATH, or pass the pfx password via stdin`
- `configuration error: [smime] pfx_path is configured but environment variable <VAR> is not set; ...`
  或 `... is empty; ...`
  - 发信/加密路径提示 `export <VAR> or pass the pfx password via stdin`；非 Windows 解密路径还会提示
    `or unset pfx_path to use the macOS keychain (security cms)`（仅 macOS 可用；Linux 仍需配置 pfx），
    Windows 为 `or unset pfx_path to use the Windows certificate store`。
  - 不会静默回退系统证书库；设置环境变量或改用 `--pfx-password-stdin`（避免在命令行内联
    赋值/写入 shell 历史）。
- 附件文件名必须为合法 UTF-8；地址/主题/附件名含控制字符会被拒绝（退出 1）。pfx 密码经 stdin
  读取时不能为空。
- Windows 未配置 pfx 时签名/加密可走原生证书库（`CurrentUser\My`），但收件人证书元数据解析仍
  需要 `openssl x509`。

### 草稿（draft）

- `invalid input: draft new requires at least one field (...)` / `draft edit requires at least one
  change (...)`：补字段或变更参数（退出 1）。
- `--bcc` 在 `draft new/edit` 被拒绝：`invalid input ... use eas-cli draft send <TARGET> --bcc`
  （退出 1）；需要密送时在 `draft send` 传入。
- `invalid input: draft send requires at least one recipient (To/Cc/--bcc)`（退出 1，不调用 SendMail）。
- SyncKey 失效（`Collection/Status=3`）会报错并提示 `eas-cli sync -f 草稿箱`：不要重放
  `draft new`/`draft edit`（Add 非幂等）。Add/Delete 的网络超时或响应异常同样结果不确定，先
  `sync -f 草稿箱` 核对再决定。
- `draft edit` 部分失败：Add 成功但删旧草稿失败时退出码仍为 **0**，`old_draft_deleted=false` +
  warning（新 ServerId 与旧 ServerId 都在输出里）；不要重跑 `draft edit`，按 warning 手动
  `eas-cli draft delete <旧> --id` 并 `sync -f 草稿箱`。
- `draft send` 部分失败：SendMail 成功但删草稿失败（含删草稿前 SyncKey bootstrap 失败；SyncKey
  缺失时先 bootstrap，在 SendMail 成功后才读取/bootstrap，其失败不阻止发信）时退出码仍为 **0**，
  `sent=true, draft_deleted=false` + warning；**绝不重跑 `draft send`**（会重复发信），按 warning 手动删草稿；
  SendMail 明确失败（HTTP 错误响应）时草稿保留并报错，可核实后重试；若为超时/网络错误等结果不确定
  情况，邮件可能已投递，不要直接重试，先核实（收件箱/已发送或其他客户端）再决定；草稿不会自动删除。
- 草稿 Sync 正文被截断（`Truncated=1`）时 `draft send/edit` 会按需 ItemOperations Fetch 全文；
  Fetch 失败会在发送/编辑前报错，草稿不变。HTML 草稿的本地 `body_is_html` 可能由 Fetch Type 1/2
  内容差异补全；外部客户端草稿若没有正文缓存会先 Fetch。
- 远端 Add/Delete/SendMail 已成功但本地 DB 写入失败：命令退出 0，输出保留 `server_id` 等远端
  结果 + warning（new/edit 的 `id=null`）；**不要重跑**对应命令（会重复创建/发信），按 warning
  用 `eas-cli sync -f 草稿箱` 或 `eas-cli draft delete <server_id> --id --local` 恢复本地状态。
- 外部 S/MIME 草稿（signed/encrypted 或含 `smime.p7m`/`smime.p7s` 特征）`draft edit`/`draft send`
  会直接拒绝；这是有意行为（避免把 S/MIME 载荷当普通附件发出）；可用 `draft delete` 删除。
- 草稿附件始终按当前 `FileReference` Fetch（认证 3、网络 4、协议 5 失败会在发送/编辑前报错，
  草稿不变；不会静默丢失附件继续发送）。

### EML 导入（`draft import` / `send --eml`）

- 两条路径共用文件/结构/From 校验（`src/eml_import.rs`）：
  - 文件错误（均 `invalid input` 退出 1，发生在取凭据/联网/写库之前）：
    `raw EML input must be a file path (standard input \`-\` is not supported)`；
    `raw EML path must be a regular file, not a symlink: <path>`；
    `raw EML path must be a regular file (directories, devices, and FIFOs are not supported): <path>`；
    `raw EML must not be empty`；`raw EML exceeds maximum allowed size of 67108864 bytes (64 MiB)`；
    `raw EML must be valid UTF-8/ASCII RFC 822 text (non-UTF-8/8bit MIME is not supported)`；
    `raw EML must use CRLF line endings (bare LF is not allowed)`（bare CR 同理）；
    `raw EML must be a complete RFC 822 message with a CRLF header/body separator`；
    `raw EML header block exceeds maximum allowed size of 262144 bytes` 等。
  - From 错误（`invalid input` 退出 1，stdout 为空，stderr 给出当前账号、检测到的 From 与
    `--fix-from` 建议；不联网、不取凭据、不建草稿/发信、不写库）：
    `top-level From address "<addr>" does not match the current account <email>; pass --fix-from ...`；
    `raw EML has no top-level From header; current account is <email>; pass --fix-from ...`；
    `raw EML has an invalid top-level From header (<reason>); detected From: <detected|(none)>; ...`。
  - `--fix-from` 仅重写顶层 From（删除所有顶层 From 字段含折叠续行，在原位置/头块最前写
    `From: <账号>`；已匹配时字节不变），其余字节保留；不会静默修正。`send --fix-from` 未配 `--eml`
    是 clap 用法错误（退出 2）。
- `draft import`：
  - Add 非幂等、不重试；网络/协议错误附带
    `draft import is not retried automatically; the server result may be unknown, check the Drafts folder before retrying`
    （退出 4/5）。SyncKey 失效等规则同 `draft new`（先 `sync -f 草稿箱`）。
  - 导入草稿本地 `body_state=import-incomplete`：`draft edit`/`draft send` 检测到该 sentinel 时返回
    `configuration error: draft <id> was imported from raw EML and cannot be used with \`draft edit\` or \`draft send\` ...`
    （退出 1）；`draft delete`/`read`/`show`/`export` 可用；已有本地行的 `sync` 不会解除保护；本地投影
    缺失（换机/新 DB 或 `draft delete --local` 后重新同步）按普通外部草稿处理，不在保护范围。
  - Add 成功但本地插入/读回失败：退出码 0，`id=null`（human `(not saved locally)`）+ `server_id` +
    warning；不要重跑 `draft import`，用 `sync -f 草稿箱` 核对。
- `send --eml`：
  - 冲突参数由 clap 拒绝（退出 2）；`--fix-from` 无 `--eml` 退出 2。
  - 收件人错误（`invalid input` 退出 1，不调用 SendMail）：
    `invalid address item in top-level To/Cc/Bcc header (<n> invalid item(s))`；
    `raw EML has no valid top-level recipients in To/Cc/Bcc headers`。
  - `--dry-run` 零网络/零凭据/零 DB 写入；实际发送单次不重试，网络错误退出 4 并提示结果可能已被
    服务器受理；HTTP 200 不保证送达。
  - 输出 warning 列出服务器行为（Message-ID 改写、缺失 Date 补当前时间、重复 Message-ID 可能
    静默不送达、投递剥 Bcc、DKIM 不保证有效、大邮件耗时、HTTP 200 不确认送达）；成功输出 Bcc 只给
    数量，不展示地址或正文。

### 状态变更（mark/move/delete）失败与结果不确定

- **明确拒绝**（本地 DB 与 SyncKey 不变）：
  - 请求前校验失败（非法 target、文件夹/消息不存在、缺本地 SyncKey、目标非邮件文件夹或与源相同、
    本地身份复查失败等）；
  - 服务器返回**可信的失败 Status**（Sync 响应整体/Collection/目标项 Status 非成功；MoveItems
    可解析的 `Status != 3`）。
- **结果不确定**（服务器可能已执行）：网络错误、超时、响应异常/畸形、响应校验不通过（缺失整体或
  目标项响应、缺非空 SyncKey、缺 Collection Status、MoveItems 缺字段、`SrcMsgId` 与请求不匹配等）。
  - `mark`/`move`/`delete` 均非幂等且不自动重试；不要凭本地 `list`/`show` 判断服务器未执行，也
    不要直接重试；优先 `sync` 相关文件夹，必要时用其他可信客户端核实服务器状态。
- **服务器成功但本地 DB 更新失败**：命令退出 1，但服务器已生效。`mark`/`delete` 的响应 SyncKey 与
  消息更新/删除/relocate 已在同一 SQLite 事务中原子提交，失败整体回滚；`move` 的本地 relocate
  也在单事务内完成（不动 SyncKey）。不会出现 SyncKey 与消息状态只提交一半的情况，但本地
  仍可能落后于服务器；应先 `sync` 核对，不要直接重复变更。
- 本地更新结果取值（JSON `local_update`）：
  - `move`：`moved` 或 `merged`（`merged` 时 `kept_message_id` 为保留的本地消息 id，`moved` 为 null）。
  - `delete`：`relocated`（`new_server_id` 为新位置，软删除进已删除项）、`merged`（`kept_message_id`
    为保留的本地消息 id）、`deleted`（永久删除）；JSON 仍按当前源码包含 `local_message_id`
    （`relocated` 为原消息 id、`merged` 为保留消息 id、`deleted` 为 null），human 输出对应附加
    `(message <id>)`。

### 读信 Fetch、HTML 与 P15 模式

- **P15 模式（默认 human / `--agent` / `--open`）的 Fetch 条件**：
  - 非 S/MIME 与顶层 detached 签名：`body_html` 缺失/为空或 `html_state != full` 时，即使
    `body_text` 非空也会 ItemOperations Fetch HTML（`BodyPreference Type=2`）并缓存；纯文本邮件走
    文本路径（`--fetch` 或 `body_state != full`）。
  - 顶层加密或顶层 opaque signedData 使用权威内层 MIME（`InnerMime`），绝不发外层 Type=2，也不
    回退外层缓存正文/HTML；顶层 detached 签名走外层正文并展示验签状态。
  - `--fetch`：非 S/MIME/顶层 detached 强制重取外层 Type=2（detached 重新验签）；顶层加密/opaque
    绕过本地 S/MIME 附件缓存，重新 Fetch `smime.p7m`/opaque `smime.p7s` 并重新解密/验签。重取或
    解密失败时保留旧附件结果 + warning，否则输出 S/MIME 错误/warning（均退出 0），且绝不回退外层
    缓存正文/HTML。
  - Fetch 失败（网络、协议/解析、Fetch 期间 HTTP 401/403）或凭据解析失败：本地有可展示内容则
    warning + 退出 0 展示本地内容；本地无内容按认证错误退出。`--fetch` 与自动 Fetch 同一降级逻辑。
- **旧模式（`--html` / `--json` / `--html --json`）保持旧 Fetch 语义**：
  - 默认纯文本读信仅在 `--fetch` 或 `body_state != full` 时取纯文本；已有非空 `body_text` 且无需
    Fetch 直接本地返回。纯文本为空/缺失、无需取纯文本、但已有完整 HTML 缓存（`body_html` 非空且
    `html_state == full`）时本地 HTML→文本（`html_fallback_used=true`），不联网、不取凭据。
  - `--html` 在 `--fetch` 或 `html_state != full` 时 Fetch HTML；`--html --fetch` 先强制取纯文本再
    强制取 HTML。已知 S/MIME 加密邮件的自动路径（非 `--fetch`）跳过相应 Fetch：默认路径写
    `fetch_warning`（HTML 阶段写 `html_fetch_warning`），`--html` 自动路径写 `html_fetch_warning`。
  - Fetch 失败（网络、协议/解析、HTTP 401/403）不论本地有无内容都 stderr warning + 退出 0，JSON 为
    `fetch_warning` / `html_fetch_warning`；实际上 P15 新路径也沿用同一降级思路。
- 凭据解析阶段 Auth 失败（解析密码/系统凭据库）：本地有可展示内容（非空正文、已缓存 HTML 或本地
  可读 S/MIME 附件）时降级为 warning + 退出 0 并展示本地内容；本地**无**任何可展示内容时返回错误
  （退出 3）。
- **S/MIME 阶段在正文阶段之后**：`read`/`smime show` 先执行正文获取；若正文阶段直接返回错误
  （例如凭据解析 Auth 失败且无本地可展示内容，退出 3；或目标解析/正文阶段身份复查失败，退出 1），
  不会进入 S/MIME 附件降级。只有正文阶段通过后，S/MIME 附件的凭据解析失败、Fetch 失败（含 Fetch
  期间 HTTP 401/403）或身份复查错误才会降级为 `smime.status=unverified` + `smime.error`、退出 0。
  S/MIME 附件本地已有可读 `smime.p7m`/`p7s` 时不解析凭据、不联网；解密后的 `InnerMime` 仅内存
  持有（`MAX_MIME_DEPTH=16`、`MAX_MIME_PARTS=1000`、`MAX_MIME_TOTAL_BYTES=64 MiB`）。严格离线只用
  `show`/`list`/`search`/`attachments`（或确认正文/HTML 无需 Fetch、本地已有可读 S/MIME 附件且
  `--open` 无需取 CID 图片时用 `read`/`smime show`）。
- **`--agent` 看起来没有格式化/缺 HTML**：这是预期，输出 `eas-blocks-v1` 结构化 blocks，不放原始
  HTML/ANSI；`smime` 是独立投影（不含 `body_text`，正文在 `body.blocks`）。需要旧 JSON 字段用
  `--json`（或 `--html --json`）。
- **内嵌图不显示 `[内嵌图片: ...]` 或 `--open` 出现占位**：默认 human 不联网取图；`--open` 优先
  本地缓存，否则 Fetch CID 图片并需通过魔数识别（PNG/JPEG/GIF/WebP），S/MIME 内层还要与
  `InnerPart.mime` 一致。超过 100 张、单张 10 MiB、总计 50 MiB 或取回/识别失败显示占位 + warning，
  不阻断页面（退出 0）。`--allow-remote` 仅恢复 HTTPS 远程图片；普通 HTTP/`file:` 永不加载。
- **`--open` 远程图片被拦截**：默认远程图片保留为 `data-eas-remote-src` 占位并 warning；需要加载
  HTTPS 图片才加 `--allow-remote`（仍禁脚本/外部 CSS/字体）。
- **`--open` 附件链接不可点击**：普通 DB 附件 fail-closed 不生成 `a href`，按清单提示
  `eas-cli download --id <message_id> <attach-id>`；S/MIME 内层附件仅 MIME/扩展名/魔数三者一致的
  raster 图片可点击，其余写 `attachment-<n>.bin` 无链接。`download` 不寻址内层附件（从预览目录取）。
- **`timed out waiting for preview lock ... after 30s`**：另一个进程正在刷新同一账号/消息预览，或
  上次异常留下锁；锁为 `.locks/<key>.lock` 的 OS 锁，进程退出会自动释放，等待 30 秒超时后退出 1，
  不会破坏已有预览目录。稍后重试即可。
- **`--open` 没弹出浏览器但命令退出 0**：stdout 为 `preview: <绝对路径>`（含 `failed to open
  browser` warning），表示预览已生成但启动器失败/无桌面会话；手动打开该 `index.html`。成功时为
  `opened: <绝对路径>`。`--open --print-path` 只打印绝对路径、不启动浏览器。
- **预览目录/清理**：位于 `<数据目录>/preview/<account_hash>/<message_id>-<server_id_hash>/`，含
  `index.html`、`body.html`、`.eas-cli-preview.json` 和 S/MIME 内层附件文件；启动时持锁清理 stale
  `.tmp`、按 marker 恢复/删除 `.old`，并删除超过 7 天且 marker 校验通过的最终目录。不要手工改
  marker 或目录结构；可整体删除 `preview/`（下次重新生成）。Unix 权限 0700/0600，Windows 受保护
  DACL 并拒绝 symlink/junction/reparse point；`D:PAI` vs `D:P` 已归一化，仍要求受保护标记 `P`。
- `... fetched body ... is truncated ... keeping partial content`：`truncated=true`，正文标记
  `partial`，不会标记 `full`，保留本地已有内容。
- `... is S/MIME encrypted; skipping body fetch ...` / `skipping HTML body fetch ...`：旧模式自动
  路径不请求加密邮件外层正文；P15 模式改为使用权威内层 MIME/重新取 p7m，不再针对外层正文报此
  warning（`--fetch` 的取回失败仍按上述降级）。
- `server returned body type N instead of HTML (2) ...`：服务器未返回 HTML，保留原 HTML 状态并
  warning。
- `read --html` 看起来内容很少或为空：可能是纯图片/无文字 HTML，转文本为空；用 `read --html`
  查看原始 HTML 本身（或 `read --json` 看 `body_html`/`html_state`）。
- `read --html` 未显示缓存 HTML：opaque signedData 或成功解密的内层载荷为权威正文时，旧 human 输出
  （含 `--html`）只显示 `smime.body_text`，为空显示 `(empty body)`，不回退缓存正文/HTML；JSON 顶层
  `body_html`/`body_text` 仍是本地缓存值。P15 模式改用 `InnerMime`，见 `smime.md`。

### 目录/数据库

- `database error: database schema version <n> is newer than supported version 4`
  - 本地库来自更新版本，不要删除；升级 eas-cli。
- 当前 schema v4，旧库打开时自动迁移且旧数据保留：v1→v2 新增 `body_html`/`html_state`；v2→v3
  新增 `body_is_html`；v3→v4 新增 4 个可空线程头缓存列（`internet_message_id`/`in_reply_to`/
  `references_header`/`reply_to_addr`）。配置有效但无本地数据时，需要本地 DB 的命令会先创建/初始化
  SQLite 后再因无账号数据失败（无配置时在配置加载阶段失败，不建 DB；见上）。
- 默认路径：配置见“配置与账号”；数据目录 macOS 为 `~/Library/Application Support/eas-cli`
  （其他 Unix，含 Linux 等仅有限支持平台，为 `dirs::data_dir()/eas-cli`；Linux 下 `dirs` 可能读取
  继承的 `XDG_DATA_HOME`，未设置时随 `HOME` 到 `~/.local/share`），Windows 为 `%LOCALAPPDATA%\eas-cli`
  （缺失时回退平台本地数据目录）；`eas.db` 与按需创建的 `attachments/`、`eml/`、`preview/`
  位于其下。Windows 可能需要
  `APPDATA`/`LOCALAPPDATA`/`USERPROFILE`。
- `configuration error: cannot determine data directory (set HOME)` /
  `cannot determine attachments directory (set HOME)`（Windows 为
  `(set LOCALAPPDATA or USERPROFILE)`）
  - 非 Windows 需设置 `HOME`（测试/演练用隔离 `HOME`；Linux 同时把 `XDG_DATA_HOME` 指向临时目录或
    显式 unset，避免打开/创建/迁移宿主机真实 `eas.db`）；Windows 检查非空 `LOCALAPPDATA`（缺失时
    回退平台本地数据目录，依赖 `USERPROFILE`）。

## 已知限制（agent 需要知道）

- 草稿：`draft edit` 是替换式（Add 新 + Delete 旧），成功后 ServerId 改变；`draft new/edit` 不支持
  `--bcc`（服务器 Sync 不回传 Bcc）；Drafts 同步固定 `FilterType=0`；多客户端并发编辑 last-write-wins。
- **EML 导入（P13）**：`draft import` / `send --eml` 都强制顶层 From 与当前账号一致（不符/缺失/
  多个/非法 `invalid input` 退出 1；只有 `--fix-from` 才仅重写顶层 From，其余字节不变）；文件须
  普通文件、非空、≤64 MiB、UTF-8/ASCII、CRLF-only、含 `\r\n\r\n`、头块 ≤256 KiB，不支持 `-` stdin。
  导入草稿带持久 `body_state=import-incomplete`，检测到该 sentinel 时 `draft edit`/`draft send` 拒绝
  （已有本地行的 `sync` 不会解除保护；换机/新 DB 或 `draft delete --local` 后投影缺失时按普通外部草稿
  处理，不在保护范围）；检查原始存储用 `export`，发原文件用 `send --eml`。raw SendMail 的服务器行为
  （Message-ID 改写、缺失 Date 补全、重复 Message-ID 可能静默不送达、投递剥 Bcc、原 DKIM 不保证、
  大邮件耗时、HTTP 200 不保证送达）仅以 warning 提示；Bcc 独立性未验证，非 UTF-8/8bit 历史 MIME
  拒绝；不规范（子部件无 MIME 头）的签名 MIME 经服务器可能被规范化而破坏验签。
- **SaveInSentItems 不生效**：服务器实测忽略 `SaveInSentItems=1`，发出的信不会出现在「已发送」；
  不要靠 sync 已发送确认发送成功。真实发信（`send`/`reply`/`draft send`）默认加 `--bcc <自己>`（当前
  账号邮箱）让副本回到收件箱，再 `sync` 收件箱按主题确认；`send --eml` 与 `--bcc` 冲突，不适用。
- **move 无 Sync 事件**：MoveItems 后服务器不会向源/目标文件夹下发 Sync 变更；客户端本地立即
  relocate。重新全量同步或在其他客户端查看前可能存在短暂不一致。
- **detached 签名验签**：仅无内嵌 eContent 的 detached `smime.p7s` 才用缓存 `Body` 验签；EAS
  `Body` 不是原始签名 MIME 实体，验签常返回 `verification_failed`，不要把该状态当成签名内容可
  验证。opaque signedData 走内嵌 eContent 验签与正文（见 `smime.md`）。
- **钥匙串/证书库授权提示**：macOS 未配置 `[smime] pfx_path` 时 `security cms` 访问登录钥匙串身份
  可能弹框并等待（锁屏/无人值守会卡住）；Windows 未配置 pfx 时原生证书库
  （`CurrentUser\My`，需有私钥、有效、EKU 为 emailProtection 或无 EKU、匹配邮箱；多张取 NotAfter
  最新，并列需 `[smime] cert_thumbprint`，接受大小写及冒号/空格/连字符分隔）可能触发智能卡/PIN
  提示。Linux/其他非 Windows 非 macOS 没有 macOS 登录钥匙串或 Windows 证书库，需用 `EAS_PASSWORD`
  并显式配置 `[smime] pfx_path` + OpenSSL；未配置 pfx 时不能解密/签名。自动化建议 `[smime] pfx_path`
  + 环境变量密码（跨平台优先）或 `--pfx-password-stdin`。
- **`certs` 仍需凭据/Transport**：全缓存命中时不发 GAL 请求，但仍需解析账号密码并构造 Transport。
  `source` 缓存命中保留原 `cert_cache.source`（可能是 `manual`/`signed_mail` 等，不限于 `gal`/`pfx`），
  新查 GAL 写 `gal`，自身 pfx 兜底为 `pfx`（Windows 未配置 pfx 时可为 `windows_store`，不写缓存）。
  缓存条目缺少 `source` 时按 `gal` 处理。
- **`watch` 重试与无变化边界**：Ping 非幂等；HTTP 5xx/协议错误直接失败（退出 5），仅网络错误在
  循环模式指数退避（2s→30s），`--once` 不重试。`Status=5` 错误为
  `Ping failed: heartbeat invalid (Status=5); valid heartbeat range is 60..=8000`，仅当服务端返回
  `HeartbeatInterval` 时才追加 `; server suggests HeartbeatInterval=<hint>`（不保证总有）。
  `Status=2` 时只同步同时在监听集合内的文件夹（未监听 id 警告一次并忽略）；本轮实际同步文件夹数为
  0 时（含只有未监听 folder 变化），循环模式短退避 1s，`--once` 输出 `no_changes` 事件
  （human `no changes`）并退出 0。`Status=1` 且 `--once` 同样输出 `no_changes` 退出 0；每个变化
  文件夹单独增量 sync（各自先做一次 FolderSync）。
- **HTML 转换/展示**：P15 默认 human 用 AST 富文本，`--agent` 用结构化 blocks，`--open` 用净化后
  原 HTML DOM；旧 `--html`/`--json` 仍走简化 HTML→文本（纯图片/仅 `<img>` 且无文字可能为空）。
  `--open` 默认拦截远程图片、脚本/iframe/表单、非白名单 CSS 与普通附件链接，属预期安全行为。
- **S/MIME 解密明文不落库**：每次 `read`/`smime show` 重新解密；解密内容与 P15 `InnerMime` 不写入
  `message.body_text`/DB，`InnerMime` 仅内存持有。旧解密临时目录/文件 Unix 为 0700/0600、离开作用域
  清理；Windows 依赖当前用户 ACL（`%TEMP%`/`%LOCALAPPDATA%`），不提供 Unix 式 POSIX mode。
- **配置项**：`[sync]` 默认 3 个月（`filter_type=6`）、`window_size=25`、`max_pages=40`；达到
  `max_pages` 时输出 `hit_max_pages` 警告（human 提示再跑一次 `sync`，写 stdout 且被 `--quiet` 抑制）。
  `[smime] cert_thumbprint` 仅用于 Windows 原生证书库身份消歧。
- **`folders` 不更新本地表 / 默认收件箱不固定**：省略 `-f` 按文件夹类型 type=2 解析收件箱（`1` 只是
  常见 server_id 示例，不保证固定；不要硬编码 `-f 1`）。`sync` 每次先 FolderSync 刷新本地文件夹
  表；`watch` 校验监听目标只用已有本地表，检测到变化进入同步时才刷新；`folders` 只查询服务器、
  不写本地表。
- **`--quiet`**：仅 `sync` 与 `watch` 的 human 输出受影响（`--json` 仍输出；错误与警告仍写 stderr）；
  human `sync` 的摘要与 `max_pages` 警告都在 stdout，均会被 `--quiet` 抑制。其他命令忽略 `--quiet`。
- **`send --dry-run`**：不联网、不取密码、不读 pfx/证书，但仍需有效配置与账号（否则退出 1）；
  也会读取正文文件与附件（文件错误会先失败）。不需要 pfx 密码/环境变量。
- **seq 漂移**：同步/标记/移动/删除后同一 seq 可能指向不同邮件；脚本请用 `--id` 或在操作前立刻
  解析。`--id` 按当前账号范围解析（不会跨账号），但同一数据目录共享 DB、`--config` 不隔离 DB；
  切换账号后本地数字 id 的语义要结合当前账号确认。
- **`read` 离线条件**：P15 默认/`--agent`/`--open` 在 HTML 缺失或 `html_state != full` 时会 Fetch
  HTML；`--open` 还可能在 CID 图片未缓存时 Fetch 图片。S/MIME 附件/内层与 `--fetch` 重取也可能
  联网；旧 `--html`/`--json` 保持旧条件。严格离线用 `show`/`list`/`search`/`attachments`，或先
  确认所需正文/HTML、S/MIME 附件、CID 图片均已本地缓存。
- **S/MIME 证书错误与 Bcc**：`send` 的证书查找/校验相关错误会把隐藏 Bcc 地址替换为 `[redacted]`；
  可见收件人的地址/原因仍可能出现在 stderr，汇报时按需最小化。
- **凭据与系统凭据库**：`EAS_PASSWORD` 非空时优先，否则 macOS 原生 Security framework 读 Keychain
  通用密码项（service `eas-cli`、account 邮箱，不经 `security` CLI 或命令行参数，支持长 UTF-8、换行与更新），
  Windows 读 Credential Manager 通用凭据（TargetName `eas-cli:<email>`，UTF-16LE blob）。
  Linux/其他非 Windows 非 macOS 无可用系统凭据库（占位后端读取固定失败、写入报仅 macOS 可用），必须用
  `EAS_PASSWORD`；官方完整支持平台为 macOS/Windows，Linux 仅有限路径可用（`EAS_PASSWORD` + 显式
  `[smime] pfx_path` + OpenSSL）。
  `EAS_PASSWORD` 为空串视为未设置；不要把它当长期存储。`security cms` 仅用于 macOS 未配置 pfx 时的
  S/MIME 收信（Linux 未配置 pfx 时会尝试执行 `security cms` 并失败，需显式配置 `pfx_path` + OpenSSL），
  与登录凭据路径无关。不要在命令行拼接密码或内联设置 pfx 密码环境变量。
- **状态变更失败**：网络超时/响应校验失败等不确定情况不要盲目重试；服务器成功但本地更新失败时
  SyncKey/服务器状态可能已变，先 `sync`/核对（详见上文“状态变更失败与结果不确定”）。
- **输出通道例外**：clap 退出 2 是 `error:` 格式（`Usage:` 可能缺省）；`watch --json` 可能先输出
  `started` 再失败；human `sync` 摘要/`max_pages` 警告在 stdout 且被 `--quiet` 抑制。
- **认证与退出码**：`EAS_PASSWORD` 若为空串视为未设置（回退系统凭据库）；不要把它当长期存储。
- **跨平台终端/信号**：Unix SIGINT/SIGTERM 为 130/143（交互式 `login` 收到信号会恢复终端回显后
  退出）。Windows 只有交互式 `login` 的密码读取注册了控制台处理器，Ctrl-C/Ctrl-Break 恢复回显并
  以 130 退出（无 SIGTERM）；`watch` 等其他命令未安装全局处理器，Ctrl-C 等中断采用平台默认控制台
  终止状态（不保证 130）。
