# eas-cli

用 Rust 写的 macOS / Windows 命令行邮件客户端，通过 **EAS 12.0**（Exchange ActiveSync）访问邮箱：同步、长轮询监听、本地查看/搜索、附件下载、发信、草稿、已读/移动/删除、S/MIME 收信解密/验签与发信签名/加密。

- 设计文档：[DESIGN.md](DESIGN.md)
- 开发计划与验收记录：[PLAN.md](PLAN.md)
- 协议与环境实测笔记：[docs/eas-notes.md](docs/eas-notes.md)

## 功能概览

- 账号与凭据：`login` 验证凭据（FolderSync）并把密码存入系统凭据库（macOS Keychain / Windows Credential Manager）；`whoami` 查看当前配置；`version` / `--version` 查看版本号（`version --json` 输出 `{"name","version"}`）。
- 同步与查看：`folders`、`sync`（增量、`--all`、进度与耗时、`--quiet`）、`watch`（Ping 长轮询，有变化时自动对变化文件夹增量同步；`--heartbeat`、`--all`、`-f`、`--once`、`--json` NDJSON）、`list`、`search`、`read`（P15 读信展示：默认终端富文本、`--agent` 结构化 JSON、`--open` 浏览器可视化预览；`--html`/`--json`/`--html --json` 保持旧原始输出）、`show`（按序号查看 id/server_id 等元信息，不输出正文、不联网）。`list`/`read` 及邮件命令默认按文件夹内由新到旧的动态**顺序序号**定位（1 = 最新）；`--id` 仍可按本地 message id / ServerId 前缀定位。
- 附件：`attachments`、`download`（安全文件名、重名去重、原子写入）。
- 发信：`send`（raw MIME，纯文本/HTML、附件、中文主题、`--dry-run`；`--reply-to <LOCAL_ID>` 按原邮件自动推导回复字段并写线程头）。
- 回复：`reply <TARGET>` 直接回复并发送；`send --reply-to` / `draft new --reply-to` 按本地邮件 id 自动推导 `Re:` 主题、收件人、引用正文与 `In-Reply-To`/`References`。
- 草稿：`draft new/edit/send/delete`（草稿箱创建、替换式编辑、发送、永久删除；固定操作草稿箱 Type=3，详见下方示例；回复草稿的线程头在 `draft edit`/`draft send` 中保留）。
- EML 导入：`draft import <FILE> [--fix-from]` 把原始 `.eml` 作为草稿存入草稿箱（导入草稿只能用 `export`/`send --eml`/其它客户端，拒绝 `draft edit`/`draft send`）；`send --eml <FILE> [--fix-from] [--dry-run] [--no-save-sent]` 原样提交 raw MIME 发信；两条路径都强制校验顶层 From 与当前登录账号一致，不符/缺失/多个/非法默认拒绝，`--fix-from` 显式接受仅重写 From 并保留其余字节。
- 状态变更：`mark`（已读/未读）、`move`、`delete`（默认移入已删除，`--permanent` 永久删除）。
- S/MIME 收信：自动检测 `smime.p7m`（加密）/ `smime.p7s`（签名），`read` / `smime show` 解密/验签后展示正文与签名者摘要（macOS 登录钥匙串 / Windows `CurrentUser\My` 原生证书库，或 pfx + openssl）；P15 解密/验签后解析内层 MIME（HTML、纯文本、内嵌 CID 图片与普通附件），供 human/`--agent`/`--open` 展示；不把解密明文写回数据库。
- S/MIME 发信：`certs` 查询/缓存收件人证书（GAL ResolveRecipients），`send --sign` / `--encrypt` / `--sign --encrypt` 生成 CMS 签名/加密邮件；Windows 未配置 pfx 时签名/加密走原生 CryptoAPI；缺任一收件人有效证书时报错不发送。

## 依赖

运行预编译二进制：

- macOS 或 Windows 10/11（macOS 使用系统自带 `security` 命令访问 Keychain；Windows 通过系统证书库 / Credential Manager 原生 API，未配置 pfx 的原生 S/MIME 不依赖 openssl）
- `openssl`（可选：`pfx_path` 路径、收件人证书元数据解析与测试；合成证书测试需 OpenSSL >= 3.5 才启用部分用例，否则自动跳过）。Windows 使用 Strawberry OpenSSL 等时如遇编译期配置路径错误，设置 `OPENSSL_CONF=NUL`

从源码构建还需要：

- Rust 工具链（edition 2021，离线构建使用仓库内 `Cargo.lock`）；Windows 需要 MSVC Build Tools（`rusqlite` bundled / `ring` 需要 C 编译器）

## 安装

### 预编译二进制（推荐）

从 [GitHub Releases](https://github.com/WalterYOO/eas-cli/releases) 下载对应系统和架构的资产，并校验同名 `.sha256`：

- macOS arm64：`eas-cli-v0.1.3-aarch64-apple-darwin.tar.gz`
- macOS x86_64：`eas-cli-v0.1.3-x86_64-apple-darwin.tar.gz`
- Windows x64：`eas-cli-v0.1.3-x86_64-pc-windows-msvc.zip`

macOS（arm64；x86_64 替换资产名）：

```bash
base="https://github.com/WalterYOO/eas-cli/releases/download/v0.1.3"
asset="eas-cli-v0.1.3-aarch64-apple-darwin.tar.gz"
curl -fsSLO "$base/$asset"
curl -fsSLO "$base/${asset}.sha256"
shasum -a 256 -c "${asset}.sha256"
tar -xzf "$asset"
mkdir -p ~/.local/bin
install -m 755 eas-cli ~/.local/bin/eas-cli
~/.local/bin/eas-cli --version
```

Windows（PowerShell）：

```powershell
$base = "https://github.com/WalterYOO/eas-cli/releases/download/v0.1.3"
$asset = "eas-cli-v0.1.3-x86_64-pc-windows-msvc.zip"
Invoke-WebRequest -UseBasicParsing -Uri "${base}/${asset}" -OutFile $asset
Invoke-WebRequest -UseBasicParsing -Uri "${base}/${asset}.sha256" -OutFile "${asset}.sha256"
$expected = (Get-Content "${asset}.sha256").Split()[0].ToLower()
$actual = (Get-FileHash -Algorithm SHA256 -Path $asset).Hash.ToLower()
if ($actual -ne $expected) { throw "SHA-256 mismatch" }
Expand-Archive -Force -Path $asset -DestinationPath pkg
New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Programs\eas-cli" | Out-Null
Copy-Item "pkg\eas-cli.exe" "$env:LOCALAPPDATA\Programs\eas-cli\eas-cli.exe" -Force
& "$env:LOCALAPPDATA\Programs\eas-cli\eas-cli.exe" --version
```

### 从源码构建（开发）

macOS / Linux：

```bash
cargo build --release --offline --locked
./target/release/eas-cli --version
./target/release/eas-cli version
# 可选：放进 PATH
install -m 755 target/release/eas-cli ~/.local/bin/eas-cli
```

Windows（PowerShell）：

```powershell
cargo build --release --offline --locked
.\target\release\eas-cli.exe --version
.\target\release\eas-cli.exe version
# 可选：复制到 PATH 中的目录（例如 %USERPROFILE%\bin）
Copy-Item .\target\release\eas-cli.exe "$env:USERPROFILE\bin\eas-cli.exe"
```

## 快速开始

```bash
# 1. 配置账号（server 只填主机名，不带 https://、端口或路径）
eas-cli login --email you@example.com --server mail.example.com
#    脚本/自动化可用 --password-stdin 从标准输入第一行读取密码；交互式 TTY 不回显

# 2. 查看文件夹（同时显示本地缓存的总数/未读数）
eas-cli folders

# 3. 同步收件箱到本地 SQLite（默认 3 个月过滤）
eas-cli sync

# 4. 列出并读取本地邮件
eas-cli list -n 10
eas-cli read 1

# 5. 发信（--dry-run 只打印 MIME 摘要，不联网、不取密码）
eas-cli send --to bob@example.com --subject "测试主题" --body "hello from eas-cli"
```

### 登录与凭据

- 密码默认存入系统凭据库：macOS Keychain（`security add-generic-password -s eas-cli -a <email>`）；Windows Credential Manager（通用凭据，TargetName `eas-cli:<email>`，UTF-16 LE blob，当前用户本机持久化）。也可用环境变量 `EAS_PASSWORD` 临时覆盖（不安全，仅供脚本/测试）。
- 配置文件：macOS/Linux 默认 `~/.config/eas-cli/config.toml`（权限 0600）；Windows 支持两种路径（均可读写）：
  1. `%APPDATA%\eas-cli\config.toml`（canonical，默认保存位置）
  2. `%USERPROFILE%\.config\eas-cli\config.toml`（兼容已有配置）
  解析顺序：`--config PATH` > 存在的 APPDATA 配置 > 存在的 `%USERPROFILE%\.config` 配置 > 默认 APPDATA。两者同时存在时使用 APPDATA 并在 stderr 提示一次。
- 同一账号重复 `login` 会更新密码/服务器并**保留 `device_id`**；换成不同邮箱会替换配置中的账号、生成新的 `device_id`，旧凭据库条目保留不动并在 stderr 提示。
- `--server` 必须为裸主机名；`--email` 必须为 `local@domain` 形式；非法输入在联网前报错（退出码 1，stdout 为空）。
- Windows 的 Credential Manager 与私钥密钥容器需要交互式用户桌面会话；通过 SSH / 服务以网络登录会话运行时，凭据读写可能返回 1312 `ERROR_NO_SUCH_LOGON_SESSION`，证书私钥导入/生成可能返回 `NTE_BAD_KEYSET`/`NTE_PERM`，请在已登录桌面的终端中运行。

## 命令行示例

**顺序序号（seq）**：在指定文件夹内按收件时间 `received_at DESC, id DESC` 排名，1 = 最新，随同步/删除/移动动态变化。`list`、`read`、`show`、`attachments`、`download`、`mark`、`move`、`delete`、`smime show` 的位置参数默认按 seq 解析；默认文件夹为收件箱（server_id `1`），`-f/--folder` 接受显示名（如 `收件箱`）或 server_id。`list` 表格同时显示 `#`（seq）与本地 `id` 两列（`--id` 兼容保留、无额外作用）；其他命令需要按本地数字 id 或 ServerId 唯一前缀定位时加 `--id`（兼容旧用法；`search` 输出仍显示本地 id）。`list --reverse` 仅把展示顺序改为旧→新，每行的 seq 仍按由新到旧计算。

```bash
# 同步
eas-cli sync                         # 默认收件箱；增量只拉变化
eas-cli sync -f 垃圾邮件
eas-cli sync --all                   # 所有邮件类型文件夹
eas-cli sync --json                  # 结构化结果，含数值 elapsed_ms
eas-cli sync --quiet                 # cron/脚本：抑制 stdout/stderr 正常输出（错误仍输出）
eas-cli sync --quiet --json          # 静默 + JSON

# 长轮询监听（Ping；有变化时只对变化文件夹执行增量 sync；Ctrl-C 结束）
eas-cli watch                        # 监听收件箱，默认心跳 60s（合法范围 60..=8000）
eas-cli watch -f 收件箱 -f 垃圾邮件  # 同时监听多个文件夹
eas-cli watch --all --heartbeat 120  # 监听所有邮件类型文件夹，心跳 120s
eas-cli watch --once --json          # 只跑一轮；NDJSON：started + sync / no_changes

# 查看与搜索
eas-cli folders --json
eas-cli list -f 收件箱 --unread -n 20
eas-cli list --reverse              # 旧→新展示，seq 列仍为原排名
eas-cli search "关键字" -f 收件箱 --unread -n 10 --json
eas-cli read 1                      # 默认 terminal 富文本（P15 human）
eas-cli read 1 --agent              # 给 agent 的结构化 JSON（schema v1，eas-blocks-v1）
eas-cli read 1 --open               # 生成并打开本地可视化预览页（净化后的原 HTML DOM）
eas-cli read 1 --open --allow-remote # 允许正文加载 HTTPS 远程图片
eas-cli read 1 --open --print-path  # 仅生成预览，stdout 输出 index.html 绝对路径
eas-cli read 1 --json               # 旧原始 JSON（body_text/body_html/smime 等字段不变）
eas-cli read 1 --html               # 旧原始 HTML 正文（不是完整页面；未缓存时 Fetch Type=2）
eas-cli read 1 --html --json        # 旧组合语义，保持兼容（JSON 含 body_html/html_state 等）
eas-cli read --latest               # 同上；--latest --reverse 读最旧一封
eas-cli read --id 1                 # 按本地 id（或 ServerId 前缀）读取
eas-cli show 1                      # 查看最新一封的 id/server_id 等元信息（不输出正文）
eas-cli show 2 -f 已发送 --json

# 导出原始 EML（映射见下）
eas-cli export 1                    # 收件箱最新一封，默认写入 <数据目录>/eml/<account>-<id>/<server_id>.eml
eas-cli export --id 62 -o /tmp/mail.eml --json
eas-cli export 1 -f 已发送 -o /tmp/sent.eml

# 附件
eas-cli attachments 1               # 收件箱最新一封的附件
eas-cli attachments --id 62         # 按本地 id
eas-cli download 1 1                # 第一参数邮件 seq，第二参数附件 id/file_reference 前缀
eas-cli download 1 1 -o /tmp/file.bin

# 发信
eas-cli send --to bob@example.com,carol@example.com --cc dave@example.com \
  --subject "周报" --body-file report.txt --attach report.pdf
eas-cli send --to bob@example.com --subject "HTML" --body "<b>hi</b>" --html
eas-cli send --to bob@example.com --bcc secret@example.com --subject "hi" --body "x"
# 注意：EAS raw SendMail 没有独立信封参数，Bcc 地址会写入提交给服务器的 raw MIME 头以完成路由；
# CLI 输出（human/JSON/dry-run）只显示 Bcc 数量，不展示地址。

# 回复（--reply-to 接受本地 message.id：正整数、当前账号、非草稿；不是 seq/ServerId）
eas-cli send --reply-to 62 --to bob@example.com --body "收到"   # 自动 Re: 主题、引用正文、线程头
eas-cli send --reply-to 62 --all --no-quote --body "收到"        # 回复全部并不引用原文
eas-cli reply 1 --body "收到"                                    # 直接回复并发送；TARGET 规则同 read/mark
eas-cli reply 1 --all --html --body "<p>收到</p>" --bcc secret@example.com
eas-cli draft new --reply-to 62 --to bob@example.com --body "回复草稿"
# 回复草稿的线程头在 edit/send 中保留；原邮件线程头按需 MIME Fetch 并缓存到 schema v4（list/search/show 不输出）。

# 草稿（固定操作草稿箱 Type=3，不使用 -f；TARGET 默认草稿箱顺序序号 1=最新，--id 按本地 id/ServerId 前缀）
eas-cli draft new --to bob@example.com --subject "草稿主题" --body "draft body"
eas-cli draft new --to bob@example.com --subject "HTML 草稿" --body "<b>hi</b>" --html --attach a.pdf
eas-cli draft edit 1 --subject "改后主题" --body "edited body"
eas-cli draft edit 1 --cc "" --text --no-attach   # 空字符串清空字段；切换纯文本；清空附件
eas-cli draft send 1 --dry-run                     # 只输出发送计划，不联网、不取密码
eas-cli draft send 1 --bcc secret@example.com      # 复用 SendMail/S/MIME 管线；成功后永久删除草稿
eas-cli draft delete 1                             # 永久删除草稿（DeletesAsMoves=0，不进已删除；注意 seq 漂移，脚本用 --id）
# 注意：EAS Sync Change 对草稿内容不生效，draft edit 采用“Add 新 MIME 草稿 + Delete 旧草稿”，成功后
# ServerId 会变化；Add 成功但删旧草稿失败时退出码仍为 0（old_draft_deleted=false + warning），不要重试 Add。
# draft new/edit 不支持 --bcc（服务器不回传 Bcc）；--bcc 仅 draft send 本次发送生效且输出只显示数量。

# EML 导入（原始 MIME 导入草稿 / 原样发信；顶层 From 必须与当前账号一致）
eas-cli draft import /tmp/mail.eml --json
eas-cli draft import /tmp/mail.eml --fix-from          # 显式接受建议：只重写顶层 From，其余字节不变
eas-cli send --eml /tmp/mail.eml --dry-run --json      # 只校验/输出计划，不联网、不取凭据、不写库
eas-cli send --eml /tmp/mail.eml --fix-from            # 原样 raw SendMail（单次不重试）

# 状态变更（成功后才更新本地库；失败不改本地状态）
eas-cli mark 1 --read
eas-cli mark 1 --unread
eas-cli move 1 垃圾邮件
eas-cli delete 1                     # 移入已删除文件夹
eas-cli delete 1 --permanent         # 永久删除
```

## 读信展示（P15：human / `--agent` / `--open`）

`read` 默认输出终端富文本；`--agent` 输出给 agent 的结构化 JSON；`--open` 生成并打开本地可视化预览页。旧 `--html` / `--json` / `--html --json` 保持原有语义不变。

```bash
eas-cli read 1                          # 终端富文本（默认 human）
eas-cli read 1 --agent                  # schema v1 JSON（body.format=eas-blocks-v1）
eas-cli read 1 --open                   # 浏览器完整邮件页（头信息栏 + 正文 iframe）
eas-cli read 1 --open --allow-remote    # 仅放行正文的 HTTPS 远程图片
eas-cli read 1 --open --print-path      # 不启动浏览器，stdout 仅输出 index.html 绝对路径
eas-cli read 1 --html                   # 旧原始 HTML 输出
eas-cli read 1 --json                   # 旧原始 JSON（body_text/body_html/smime 等）
eas-cli read 1 --html --json            # 旧组合语义，保持兼容
```

- **模式兼容矩阵**（未列出的组合退出 2）：默认 human；`--agent` 与 `--json`/`--html`/`--open` 互斥（含全局 `--json`）；`--open` 与 `--json`/`--html`/`--agent` 互斥；`--allow-remote`/`--print-path` 只与 `--open` 同用；`--fetch`、`--id`、`-f/--folder`、`--latest/--reverse` 可与任一合法模式组合。
- **HTML Fetch 策略**（默认 human / `--agent` / `--open`，P15 以 HTML 为目标）：
  - 非 S/MIME 与顶层 detached 签名：`body_html` 缺失/为空或 `html_state != full` 时，即使 `body_text` 非空也通过 ItemOperations Fetch `BodyPreference Type=2` 取 HTML 并缓存；成功后用 HTML 渲染。Fetch 的认证/网络/协议错误或凭据解析失败时，只要本地有可用正文/HTML/S/MIME 内容就 warning + exit 0 降级（回退本地缓存），否则沿认证错误码退出；纯文本邮件走文本路径。
  - S/MIME 按 **CMS 结构与所在 MIME 层级** 路由：顶层加密（enveloped-data）或顶层 opaque signedData 使用权威内层 MIME（HTML/纯文本），**不回退**外层缓存正文/HTML，也不发外层 Type=2 Fetch；顶层 detached 签名使用外层正文并按外层候选验签；解密/验签后的内层 signed/opaque 继续按权威内层递归。
  - `--fetch`：非 S/MIME 与顶层 detached 强制重取外层 Type=2（detached 重新验签）；顶层加密/opaque **绝不**发外层 Type=2，而是绕过本地 S/MIME 附件缓存，重新 Fetch 对应 `smime.p7m`/opaque `smime.p7s` 后重新解密/验签；失败时保留旧结果并 warning，或输出 S/MIME 错误/warning（exit 0），绝不回退外层缓存正文/HTML。
- **默认 human 终端富文本**：邮件头（主题/From/To/Cc/时间/S/MIME 状态/附件摘要）→ AST 正文（ANSI 粗/斜/下划线/颜色/反显，`NO_COLOR` 禁用自身 ANSI；链接 `文本 (URL)`；表格按终端宽度对齐 CJK，超宽先压缩/换行，仍超宽降级逐行卡片并提示 `--open`；引用缩进；内嵌图片占位 `[内嵌图片: 文件名]`）→ 附件/内嵌图清单与 warnings。所有终端输出先净化 C0/C1 控制字符与 ESC/CSI/OSC。
- **`--agent` 结构化 JSON（schema v1）**：不再需要 `--json`，输出 UTF-8、稳定排序、无 ANSI/原始 HTML/CSS；错误写 stderr，stdout 不输出半截 JSON。字段固定：
  `schema_version`(`1`)、`id`、`folder`、`server_id`、`subject`、`from`、`to`、`cc`、`date`（RFC3339 UTC 或 `null`）、`body{format:"eas-blocks-v1",blocks}`、`links`、`attachments`、`inline_images`、`smime`、`warnings`、`truncated`。
  - blocks 类型：`paragraph`、`list`（`ordered/items`）、`table`（`headers`、`rows`、可选 `spans`，`row/col` 为剔除表头后的 0-based 数据网格坐标）、`image`（`name/content_id/alt`，不内联 base64）、`code`；可带 `quoted:true` 表示引用历史。
  - 附件对象统一为 `{id,name,size,inline,content_id,source,index}`：`source` 为 `message`（`id` 为本地附件 id、`index:null`）或 `smime_inner`（`id:null`、`index` 为内层 0-based）；`inline_images` 只含正文实际引用的 `inline:true` 项（按出现顺序去重）。
  - `smime` 为独立投影：`null` 或 `{kind,status,backend,signer,warning,error}`（`signer` 为 `{subject,issuer,email}` 或 `null`；不含 `body_text`，正文统一在 `body.blocks`）。`--json` 的旧 `smime` 结构保持不变。
  - 兼容规则：破坏性变更（删/改名、改类型/语义、新增必填字段或排序变化）必须递增 `schema_version` 并升级 `body.format`；v1 内只追加可选字段或新 block type，消费者应忽略未知字段、跳过未知 block type。
- **`--open` 本地可视化预览**：
  - 生成 `<数据目录>/preview/<account_hash>/<message_id>-<server_id_hash>/`：`index.html`（受信任头信息栏：主题/From/To/Cc/时间/S/MIME 状态/附件列表与大小/warnings，均 HTML 转义）、`body.html`（净化后的原 HTML DOM；纯文本用严格转义 `<pre>`）、`.eas-cli-preview.json` marker（`version/tool/account_hash/folder_id/message_id/server_id/server_id_hash/created_at`）；S/MIME 内层附件另写 `attachment-<n>.<ext|bin>`。正文用 `<iframe id="mail-body" sandbox="" src="body.html">` 隔离（不启用任何 `allow-*`），外壳与正文分别有 CSP（`default-src 'none'; script-src 'none'; ...`，外壳仅 `frame-src file:` 加载同目录 `body.html`）。
  - 净化与远程资源：DOM allowlist 剥离 `script`/`iframe`/`frame`/`object`/`embed`/`form`/`base`/`meta`/`link`/`svg`/`math`/`template`/`noscript`、`on*` 事件与危险 URL，原始 HTML 自带的 `data:` URL 一律剥离；CSS 仅保留安全声明，拒绝 `@import`/`url()`/`image-set()`/`expression()`/`behavior`。`cid:` 图片按魔数识别 PNG/JPEG/GIF/WebP 后内嵌 `data:image/...`（单张 ≤10 MiB、唯一 CID ≤100、累计 ≤50 MiB）；无法识别/SVG/超限显示占位 + warning。默认阻止远程图片并写 `data-eas-remote-src` 占位与 warning；`--allow-remote` 仅放行正文 HTTPS 图片（仍禁脚本/外部 CSS/字体/`file:`）。
  - 附件边界：普通 DB 附件一律 fail-closed，不生成 `a href`，只列清单并提示 `eas-cli download --id <message_id> <attach-id>`；S/MIME 内层附件仅当 `InnerPart.mime`、扩展名与魔数三者一致且为 PNG/JPEG/GIF/WebP 时写 `attachment-<n>.<ext>` 并允许头栏链接，其余写 `attachment-<n>.bin` 且无链接（PDF/SVG/HTML/JS/宏等主动内容不可点击）。`download` 不寻址内层附件，可通过 `--open` 预览目录获取。
- **预览目录生命周期**：替换协议为 `.tmp-*` 构建 → 最终目录存在时改名为 `.old-*` → `.tmp-*` 原子改名为最终 → 删除 `.old-*`；失败按 marker 校验回滚/留待启动清理。锁为 `<account_hash>/.locks/<key>.lock` 的 OS 排他文件锁（等待最多 30 秒，超时 exit 1）；启动清理持锁删除 `.tmp-*`、按 marker 恢复/删除 `.old-*`，并清理 marker 匹配且超过 7 天的最终目录。Unix 目录 0700/文件 0600，Windows 受保护 DACL，拒绝 symlink/junction/reparse point；预览内容不写回 SQLite。
- **浏览器输出**：启动成功输出 `opened: <index.html 绝对路径>`；启动失败输出 `preview: <index.html 绝对路径>` + warning，exit 0；`--open --print-path` 不启动浏览器，stdout 仅输出一行 `index.html` 绝对路径。预览目录含邮件内容，除启动时 7 天保留清理外，也可按需手动删除对应目录。

## S/MIME

### 配置

`config.toml` 可选 `[smime]` 段（整段缺失时使用默认值）：

```toml
[smime]
pfx_path = "/path/to/identity.pfx"     # PKCS#12 身份文件；设置后优先用 openssl（非交互、不弹钥匙串/证书库提示）
pfx_password_env = "EAS_PFX_PASSWORD"  # p12 密码从该环境变量读取（默认 EAS_PFX_PASSWORD）
ca_file = "/path/to/chain.pem"         # 可选；验签校验证书链，未设则 -noverify 并标注未校验证书链
default_mode = "plain"                 # 可选：plain | sign | encrypt | sign_encrypt（CLI --sign/--encrypt 覆盖）
cert_thumbprint = "AA:BB:CC:..."       # 可选；Windows 原生证书库多张匹配时指定 SHA-1 指纹（大小写/冒号可省略）
```

- pfx 密码只经环境变量或 stdin 传给 `openssl` 子进程，不进入命令行参数、配置文件、数据库或日志。
- `pfx_path` 已配置但对应环境变量未设置时返回明确配置错误（不静默回退系统证书库：macOS 钥匙串 / Windows 证书库）。
- Windows 不配置 `pfx_path` 时使用当前用户个人证书库 `CurrentUser\My`：将 S/MIME 证书连同私钥导入该库（如 `certutil -user -importpfx identity.pfx`、`certmgr.msc` 或 PowerShell `Import-PfxCertificate`）；程序只读打开证书库，私钥不导出、不落临时 pfx/key 文件。多张可用身份并存时用 `cert_thumbprint` 指定 SHA-1 指纹（大小写与冒号/空格可省略）。

### 收信（解密 / 验签）

```bash
eas-cli sync
eas-cli read 1               # 默认序号；检测 S/MIME 后自动尝试解密/验签并展示正文
eas-cli smime show 1 --json  # 同样按 seq，--id 可改用本地 id / ServerId 前缀
```

- 加密邮件（`smime.p7m`）：配置了 `pfx_path` 时用 `openssl pkcs12` + `openssl cms -decrypt`；未配置时 macOS 用 `security cms -D`（登录钥匙串身份，首次可能弹授权框，锁屏/无人值守会等待），Windows 用原生证书库 `CurrentUser\My`（CryptoAPI，私钥不导出、不落临时文件；可能触发智能卡/PIN 系统提示）。
- 解密出的 signedData / MIME 会继续拆包：内层签名在 macOS/Linux 用 `openssl cms -verify`（未配置 `ca_file` 时 `-noverify`），在 Windows 未配置 `pfx_path` 时用原生 CryptoAPI 验签。P15 把解密/验签成功后的内层 MIME 解析为 `InnerMime`（HTML、纯文本、内嵌 CID inner parts、普通附件；数据仅在内存持有、受总量 64 MiB 限制、不落临时文件）；默认 human/`--agent`/`--open` 按内层 HTML/文本渲染并可用内层 CID 图片与附件，成功解密的内层载荷（含内层 opaque signedData）为权威正文，正文为空/仅附件时不回退外层缓存正文/HTML。旧 `--html`/`--json` 保持旧行为：`--html` 只显示 `smime.body_text`，`--json` 的 `smime` 结构不变。配置 `ca_file` 时在 Windows 上原生校验证书链，失败保留正文并给出 warning/error。
- Windows 身份选择：`CurrentUser\My` 中有私钥、当前有效、EKU 含 `emailProtection`（或无 EKU，按 RFC 5280 视为不限用途；带其他 EKU 而无 `emailProtection` 会被拒绝）、邮箱匹配的证书；多张取 `NotAfter` 最新，仍不唯一时用 `[smime] cert_thumbprint` 指定。
- 签名邮件：opaque `signed-data`（`smime.p7s` 内嵌 eContent）直接验签并提取内嵌正文；detached `multipart/signed` 若服务器不提供原始签名 MIME 实体则验签可能返回 `verification_failed`，不会冒充 valid。
- 解密/验签过程中产生的临时文件：macOS/Linux 位于 0700 临时目录、文件 0600；Windows 在创建时即应用仅当前用户/SYSTEM/Administrators 的受保护 DACL（目录带继承标志），收紧既有文件时拒绝 symlink/junction/reparse point，结束后自动清理；解密明文不写入 `message.body_text`。
- 失败时 `read` 不崩溃：默认 human/`--agent`/`--open` 展示 S/MIME 状态、脱敏错误与 warning 并退出 0；旧 `--json` 的 `smime` 字段包含 `kind`/`status`/`backend`（`openssl_pfx`/`openssl`/`security_cms`/`windows_store`）/`signer`/`body_text`/`warning`/`error`。

### 发信（签名 / 加密）

```bash
# 查询并缓存收件人证书（默认缓存优先，未命中查 GAL；--refresh 强制重查）
eas-cli certs bob@example.com --json
eas-cli certs alice@example.com bob@example.com --refresh

# 仅签名（macOS/Linux 需要 pfx；Windows 未配置 pfx 时用当前用户证书库身份）
EAS_PFX_PASSWORD=... eas-cli send --to bob@example.com --subject "签名" --body "hi" --sign
# 仅加密（不需要 pfx；收件人证书 = To + Cc + Bcc + 自己；Windows 未配置 pfx 时用原生 CryptoAPI）
eas-cli send --to bob@example.com --subject "加密" --body "hi" --encrypt
# 先签名后加密
EAS_PFX_PASSWORD=... eas-cli send --to bob@example.com --subject "密文" --body "hi" --sign --encrypt
# 临时指定 pfx / 从 stdin 读 pfx 密码（不与 --body-file - 同用）
eas-cli send --to bob@example.com --subject "hi" --body "x" --sign --pfx /path/id.pfx --pfx-password-stdin
```

- 模式：`--sign`（仅签名，opaque `application/pkcs7-mime; smime-type=signed-data`）、`--encrypt`（仅加密，`enveloped-data`，AES-128-CBC）、两者同用为 sign-then-encrypt；都不加为普通明文（与 P5 一致）。
- 加密前对全部收件人（To + Cc + Bcc + 自己，去重）取有效证书：缓存 → 未命中一次 `ResolveRecipients`（每个地址独立 `<To>`）→ 写 `cert_cache`（source=`gal`）→ 仍缺则报错并列出缺失地址与原因，**不发送、不降级明文**。自身证书可回退从所配置 pfx 的 signer cert 提取。
- 证书校验：有效期、EKU `emailProtection`、KeyUsage 加密用途、证书 email 与地址匹配；多张取最新有效（最晚 `notAfter`）。
- `--dry-run` 不联网、不读 pfx、不取证书，输出模式与外层头摘要（不泄露 Bcc 地址）。
- pfx 支持旧 PBE 算法回退（`openssl pkcs12 -legacy`）；临时提取的 `key.pem`/`signer.pem`/`chain.pem`：macOS/Linux 位于 0700 目录、0600 权限，Windows 为当前用户受保护 DACL，成功/失败后清理。
- Windows 未配置 pfx 时签名使用 `CryptSignMessage`（SHA-256、opaque attached，并嵌入系统链中的非根中间证书）、加密使用 `CryptEncryptMessage`（AES-128-CBC），身份来自 `CurrentUser\My`；私钥只通过系统证书库/CNG 使用，不导出。验签链校验仅使用 `ca_file` 根证书与 CMS 内嵌/附加中间证书并禁用 AIA 联网；收件人证书元数据解析仍经 `openssl x509`（需要 openssl）。

## EML 导出

`eas-cli export <TARGET> [-f/--folder <NAME>] [--id] [-o/--output <PATH>] [--json]`
联网通过 `ItemOperations Fetch`（`BodyPreference Type=4` + `AirSync:MIMESupport=2`）取回服务器存储的完整原始 RFC822 MIME 并写入 `.eml`；不做解密、验签或 MIME 重建；不会把原始 MIME 缓存进本地 DB，也不修改业务数据。

- `TARGET` 规则同 `read`/`download`：默认文件夹内 seq（默认收件箱）；`--id` 为布尔开关，按当前账号解析本地 id 或 ServerId 唯一前缀并忽略 `-f`。
- 默认路径 `<数据目录>/eml/<safe_account>-<account_id>/<safe_server_id>.eml`，目录 0700、文件 0600（Windows 为当前用户私密 DACL）；已存在则使用 `<safe_server_id>-2.eml`、`-3.eml`…（不覆盖，按平台/卷大小写与 Unicode 规范化规则避免碰撞）。`-o PATH` 显式指定目标文件，已存在则原子替换。
- `--json` 仅输出本地缓存元数据：`id`, `folder_id`, `folder_server_id`, `server_id`, `subject`（缺失为 `null`）, `path`, `bytes`, `body_type`, `truncated`。stdout/stderr/错误不含原始 MIME 内容或服务器响应片段。
- 需要联网与凭据；协议错误（如服务器回退 `Body.Type=1`、截断、长度不符）退出 5；输入/文件/DB 错误退出 1，用法错误退出 2。

## EML 导入

`eas-cli draft import <FILE> [--fix-from] [--json]`
`eas-cli send --eml <FILE> [--fix-from] [--dry-run] [--no-save-sent] [--json]`

- 两条命令都先校验顶层 `From`：必须是恰好一个合法地址（允许显示名，裸地址与当前配置账号大小写不敏感一致）；不符、缺失、多个或非法默认 `InvalidInput` 退出 1，stdout 为空，stderr 给出当前账号、检测到的 From 与 `--fix-from` 建议；此时不取凭据、不联网、不建草稿、不写本地库。
- `--fix-from` 表示显式接受建议修正：仅把所有顶层 `From` 字段重写为单行 `From: <当前账号>`（已匹配时字节不变，`from_corrected=false`）；其它头（Date/Message-ID/Bcc/Sender/DKIM-Signature 等）、正文、附件、内层 MIME 与 S/MIME CMS 实体逐字节保留。绝不静默修正或交互式提示。
- `draft import`：原始 MIME 经 `Sync Add Body.Type=4` 建草稿箱草稿（非幂等、单次不重试）；成功输出 `id`/`server_id`/`bytes`/`from_corrected`/`from_original`/`from_final`/`warning`，不输出正文与 Bcc 地址。导入草稿在本地带持久 sentinel `body_state=import-incomplete`，`sync`/读信/回复不会清除；`draft edit` 与 `draft send` 始终拒绝（会重建 MIME、非字节保真），请用 `send --eml`、`export` 或其它邮件客户端；`draft delete`/`read`/`show`/`export` 可用。
- `send --eml`：`--eml` 与 `--to/--cc/--bcc/--subject/--reply-to/--all/--no-quote/--body/--body-file/--html/--attach/--sign/--encrypt/--pfx/--pfx-pass-stdin` 冲突；收件人只从最终 MIME 顶层 To/Cc/Bcc 解析（任一非法或为空退出 1），不修改收件人头、不重签/加密。`--dry-run` 零网络、零凭据、零 DB/缓存写入；正式发送经 raw `SendMail` 单次不重试，网络错误退出 4 并提示可能已被服务器受理。输出沿用 send 结构并增加 `from_corrected`/`from_original`/`from_final`；不输出正文与 Bcc 地址（Bcc 只给数量）。
- 输入限制：仅普通文件、非空、≤64 MiB、UTF-8/ASCII、CRLF-only、含 `\r\n\r\n`、头块 ≤256 KiB；不支持标准输入。
- 已知服务器行为（输出 warning）：raw SendMail 始终改写 Message-ID、缺失 Date 时补当前时间、重复原 Message-ID 可能静默不送达、投递时剥离 Bcc 头、原 DKIM 头保留但不可假定仍有效、大邮件耗时较长、HTTP 200 不保证送达；draft import 存储字节保真但不保存本地可安全重建的 MIME 语义。

## 本地数据

- 数据目录：macOS/Unix `~/Library/Application Support/eas-cli`（`dirs::data_dir()/eas-cli`）；Windows `%LOCALAPPDATA%\eas-cli`（`dirs::data_local_dir()`，不用 Roaming）。
- SQLite：`<数据目录>/eas.db`（`message` / `attachment` / `folder` / `sync_state` / `cert_cache` / `account` 等表）。
- 附件默认目录：`<数据目录>/attachments`。
- `read --open` 预览目录：`<数据目录>/preview/<account_hash>/`（最终目录、`.locks` 锁文件、启动清理；Unix 0700/0600，Windows 受保护 DACL；不写入 SQLite）。预览目录含邮件内容，保留期 7 天，详见「读信展示（P15）」。
- Windows 路径随 `APPDATA`/`LOCALAPPDATA`/`USERPROFILE` 变化；测试/演练可用隔离的 `HOME` 或 Windows 对应环境变量 + `--config PATH`。

## 输出约定与退出码

- 默认 human 输出（表格/详情）；`read` 默认输出 P15 终端富文本；`--json` 输出结构化 JSON，`read --agent` 输出 schema v1（`eas-blocks-v1`）JSON，`read --open` 输出 `opened:`/`preview:` 行或 `--print-path` 的绝对路径。`--json`/`--agent` 下错误信息始终写 stderr，stdout 不输出半截 JSON。
- 退出码：`0` 成功；`1` 一般/配置/数据库/输入错误；`2` 用法错误（clap 参数解析）；`3` 认证失败；`4` 网络错误；`5` 协议/WBXML/服务器 Status 错误；`130`/`143` 被 SIGINT/SIGTERM 中断。
- 错误/S-MIME 诊断摘要经脱敏与截断，不打印密码、私钥或完整子进程敏感 stderr。

## 已知限制

- 目标服务器上 `SaveInSentItems=1` 不生效，发出的信不会自动出现在「已发送」。
- 移动邮件（MoveItems）后服务器不会向源/目标文件夹下发 Sync 变更事件；客户端成功后本地 relocate 消息行/更新 ServerId。
- EAS Body 对加密邮件为空、对签名邮件是提取后的文本；opaque `signed-data`（`smime.p7s` 内嵌正文）会直接验签并提取正文，detached `multipart/signed` 若服务器不提供原始 MIME 实体则可能为 `verification_failed`。
- `security cms` 访问钥匙串身份可能弹授权框；Windows 原生证书库可能触发智能卡/PIN 提示；自动化场景建议配置 `[smime] pfx_path` + 环境变量密码。
- Windows 未配置 pfx 的收信解密/验签/签名不依赖 openssl；收件人证书元数据解析（`certs`、`send --encrypt` 的 GAL/缓存校验）仍需要 openssl。
- Windows 原生 S/MIME 身份需要有效私钥（`CurrentUser\My`），私钥访问可能触发智能卡/PIN 系统提示；非交互网络登录会话下无法导入/使用私钥密钥容器。
- `cert_cache` 的 `certs` 命令当前仍需能解析凭据/构造 Transport（与其它联网命令一致）；全缓存命中时不会实际发请求。
- `watch` 在 Ping 遇到 HTTP 5xx 时按非幂等请求失败退出（不会无限重试）；网络错误会指数退避重试（`--once` 不重试）。
- `watch` 对每个变化的文件夹分别调用一次增量 `sync`（每个文件夹会先做一次 `FolderSync` 刷新文件夹表）。
- 读信展示：默认 `read` 已改为 P15 终端富文本（不再使用旧的简化 HTML→文本转换视图）；依赖旧文本格式的脚本请改用 `--json`（旧字段）或 `--agent`（`eas-blocks-v1`）。旧 `--html` 仍输出原始 HTML 片段/旧语义，需要完整可浏览页面用 `--open`。`--open` 默认阻止远程图片且普通 DB 附件一律无下载链接；预览目录含邮件内容，启动清理只处理 marker 匹配且超过 7 天的目录，必要时手动删除。S/MIME 内层附件只出现在 `--agent` 的 `attachments`/`inline_images`（`source:"smime_inner"`）与 `--open` 预览目录（`attachment-<n>.<ext|bin>`），`download` 暂不寻址内层附件。
- 回复线程头：普通 Sync 字段不含 `Message-ID`/`In-Reply-To`/`References`/`Reply-To`；`reply` / `send --reply-to` / `draft new --reply-to` 需要时按需 MIME Fetch 单封原邮件并缓存 4 个线程头列（`TruncationSize` 对 MIME Fetch 不生效，响应包含完整 MIME）。`--dry-run` 不 Fetch、不取凭据、不写缓存，`threading_unavailable`/`warnings` 提示计划可能不完整。`--reply-to` 只接受本地 `message.id`（非 seq/ServerId），不继承原邮件附件；`reply` 不接受 `--to/--cc/--subject`，需覆写时用 `send --reply-to`；自动推导遇非法地址跳过并 warning，显式地址非法退出 1。`Reply-To` 需恰好一个合法地址，否则回退 `From`。外部客户端创建的草稿与本地无缓存的原邮件无法恢复原邮件 id/线程头；`draft edit`/`draft send` 对 reply-origin 草稿保留线程头并在输出中增加固定 7 个回复字段，普通草稿输出不变。
- 草稿：`draft edit` 是替换式编辑（`Sync Change` 对草稿内容不生效），成功后 ServerId 改变，旧草稿被永久删除；多客户端并发编辑同一草稿为 last-write-wins。`draft new/edit` 不支持 `--bcc`（服务器 Sync 不回传 Bcc）；`--bcc` 仅 `draft send` 本次发送生效。外部 S/MIME 草稿不支持 `draft edit`/`draft send`（`draft delete` 可删）。服务器不回传草稿原生正文类型，HTML/纯文本由本地 `body_is_html` 记录或按 ItemOperations Fetch Type 1/2 内容差异判断；草稿正文被 Sync 截断时，`draft send/edit` 会按需 Fetch 全文；草稿附件始终按当前 `FileReference` Fetch（不信任本地缓存），取不到则拒绝操作。远端已成功但本地清理失败时按 warning 用 `draft delete <server_id> --id --local` 清理本地陈旧行（不联网）。
- 数据库 schema v1→v2 自动迁移（新增 `body_html` / `html_state` 列，旧数据保留）；v2→v3 自动迁移（新增 `body_is_html` 列，旧数据保留）。回复功能 v3→v4 自动迁移（新增 `internet_message_id`/`in_reply_to`/`references_header`/`reply_to_addr` 四个可空列，旧数据保留）。
- `export` 导出服务器存储的原始 MIME（加密信保持原始信封、不解密；签名信不重新验签），不缓存原始 MIME；默认路径不覆盖已有文件，`-o` 才原子替换。`export` 需要联网，离线不可用。
- EML 导入：`draft import` 的草稿被本 CLI `draft edit`/`draft send` 拒绝（导入草稿保护）；需检查原始存储用 `export`，发送原文件用 `send --eml`。Bcc 独立性仍未验证（单账号无第二自有地址）；非 UTF-8/8bit 历史 MIME 拒绝；不规范（子部件无 MIME 头）的签名 MIME 经服务器可能被规范化而破坏验签，规范 S/MIME 签名实体经 raw SendMail 验签通过。

## 开发与测试

```bash
cargo fmt --all -- --check
cargo build --offline --locked
cargo test --offline --locked                              # 单元测试 + tests/cli.rs 集成测试
cargo clippy --offline --locked --all-targets -- -D warnings
cargo build --release --offline --locked
```

Windows（PowerShell）：

```powershell
$env:OPENSSL_CONF = "NUL"                  # 使用 Strawberry OpenSSL 时避免编译期配置路径错误
$env:EAS_TEST_WINDOWS_CERT_STORE = "1"     # 可选：启用真实 CurrentUser\My 只读身份查找测试
cargo test --offline --locked
```

`EAS_TEST_WINDOWS_CREDENTIALS=1` 可在交互式 Windows 桌面会话中启用 Credential Manager 真实往返测试；`EAS_TEST_WINDOWS_INTERACTIVE=1` 启用导入临时合成证书的 `CurrentUser\My` 原生签名/解密/链嵌入往返测试（测试自动清理证书与密钥容器）。这两类交互式测试在普通 CI 中跳过，需手动验收。CI（`.github/workflows/ci.yml`）在 `macos-latest` 与 `windows-latest` 上运行 fmt、clippy、非交互 test 与 release build。

测试全部离线运行：使用 mock transport、临时目录与测试时生成的合成证书/密钥/消息，不含真实凭据、私钥或邮件内容。
