---
name: eas-cli
description: >-
  Operate eas-cli, the cross-platform (macOS/Windows) command-line email client for a company EAS 12.0
  mailbox: check account, list folders, sync mail into local SQLite, list,
  search, read (human rich terminal view, `--agent` structured JSON schema v1, `--open` browser preview,
  legacy `--html`/`--json`, and S/MIME decrypt/verify with inner MIME), inspect metadata,
  list/download attachments, export raw .eml (original MIME), import raw .eml as a draft
  (`draft import`) or send raw .eml unchanged (`send --eml`), create/edit/send/delete drafts,
  send/reply mail (plain/HTML/attachments, S/MIME sign/encrypt, reply threading headers),
  mark read/unread, move, delete, watch for new mail via long-polling, and query/cache
  recipient S/MIME certificates. Use when the
  user mentions eas-cli, EAS 邮箱, 公司邮箱, 工作邮箱, 同步邮箱/同步公司邮箱, 收件箱,
  读邮件, 发邮件, 搜索邮件, 查看文件夹, 附件/下载附件, 草稿/草稿箱, 导入 EML/EML 导入,
  发 EML/原始邮件, 标记已读/未读, 移动邮件, 安装 eas-cli/找不到 eas-cli,
  删除邮件, 监听新邮件/watch, S/MIME 加密或签名邮件, 证书/certs, or asks to
  access a company mailbox from the command line.
---

# eas-cli

`eas-cli` 是跨平台（macOS/Windows）命令行客户端，通过 EAS 12.0（Exchange ActiveSync）访问公司邮箱。
**平台支持**：官方完整支持 macOS / Windows；Linux 仅有限路径可用（设置 `EAS_PASSWORD`，S/MIME 需显式
`[smime] pfx_path` + OpenSSL；无可用系统凭据库，未配置 pfx 时不能使用 macOS 登录钥匙串/`security cms`）。
邮件缓存在本地 SQLite：`list`/`search`/`show`/`attachments` 只访问本地数据（不发网络请求）；
同步、发信、草稿写入、EML 导入、状态变更联网；`read`（HTML/内嵌图/S/MIME 按需）、`smime show`、`watch`、`certs` 按需联网。
不要凭想象拼参数，先看本文件与对应 reference。

## 先读哪个文件

- 本文件：判断流程、选择命令、安全确认边界。
- `references/commands.md`：每个子命令的完整参数、默认值、输出/JSON 字段、离线/联网行为（需要精确参数或解析 JSON 时读）。
- `references/smime.md`：`certs`、S/MIME 解密/验签、`--sign/--encrypt`、pfx/系统证书库与证书校验（涉及时读）。
- `references/troubleshooting.md`：错误信息、退出码、已知限制与踩坑（失败或行为异常时读）。

## 调用前检查

1. 找二进制：Unix 用 `command -v eas-cli`，Windows 用
   `Get-Command eas-cli -ErrorAction SilentlyContinue`；若 `PATH` 中没有但
   `~/.local/bin/eas-cli`（Windows `%LOCALAPPDATA%\Programs\eas-cli\eas-cli.exe`）存在，直接用绝对路径。
   若当前仓库已有可用构建（如 `./target/release/eas-cli` 或 `.\target\release\eas-cli.exe`）也可直接用。
   **不要为了使用 skill 去 clone 仓库或执行 `cargo build`**。找不到时按下方「安装 eas-cli（GitHub
   Release）」先询问用户，确认后安装；不得自动下载。用 `<eas-cli> --version` 或
   `<eas-cli> --json version`（输出含 `name`/`version`）确认可用。
2. 确认账号（离线）：`eas-cli whoami`（或 `--json`）。默认配置路径：
   - macOS/Linux（Linux 仅有限支持）：`~/.config/eas-cli/config.toml`；
   - Windows：`%APPDATA%\eas-cli\config.toml`（canonical，兼容 `%USERPROFILE%\.config\eas-cli\config.toml`）；
   - `--config PATH` 始终优先；Windows 两处配置并存时用 canonical 并在 stderr 警告。Unix 权限 0600；
     Windows 依赖当前用户 profile ACL。
3. 默认数据目录：macOS `~/Library/Application Support/eas-cli`；Windows `%LOCALAPPDATA%\eas-cli`；
   其他 Unix（Linux 等，仅有限支持）为 `dirs::data_dir()/eas-cli`（Linux 下取 `XDG_DATA_HOME` 或
   `$HOME/.local/share`）。`eas.db`、`attachments/`、`eml/`、`preview/` 均在其下（不是所有路径都只跟随 `HOME`；
   Windows 可能需要 `APPDATA`/`LOCALAPPDATA`/`USERPROFILE`，Linux 数据目录还可能继承
   `XDG_DATA_HOME`，非 Windows 配置依赖 `HOME`）。
4. 演练隔离：Unix 用 `HOME=/tmp/eas-cli-sandbox eas-cli --config /tmp/eas-cli-sandbox/config.toml ...`；
   Linux 必须同时把 `XDG_DATA_HOME` 指向临时目录（如 `XDG_DATA_HOME=/tmp/eas-cli-sandbox/data`）
   或显式 unset（`env -u XDG_DATA_HOME`），否则可能继承宿主机值打开/创建/迁移真实 `eas.db`；
   macOS 数据目录随 `HOME`（`~/Library/Application Support`），无需额外变量；Windows 同时把
   `USERPROFILE`/`APPDATA`/`LOCALAPPDATA` 指向临时目录。不要在隔离演练中访问真实
   Keychain / Windows Credential Manager 或真实邮箱。全局选项：`--config PATH`、`--json`、
   `-q/--quiet`（只影响 `sync`/`watch` 的 human 输出；`--json` 仍输出，错误/警告仍写 stderr；
   human `sync` 写在 stdout 的 `max_pages` 警告也会被 `--quiet` 抑制）。

### 安装 eas-cli（GitHub Release）

本 skill 对应的 release 版本为 **v0.2.0**。只从官方仓库
`https://github.com/WalterYOO/eas-cli/releases` 下载。

**触发条件**：找不到可执行二进制，且安装路径下也没有可用的 `eas-cli`。不要自动下载、不要 clone、
不要执行 `cargo build`。

**1. 确定资产与安装路径**

| 系统 | 判断 | target | 资产（版本 `v0.2.0`） | 安装路径 |
| --- | --- | --- | --- | --- |
| macOS | `uname -m` = `arm64` | `aarch64-apple-darwin` | `eas-cli-v0.2.0-aarch64-apple-darwin.tar.gz` | `~/.local/bin/eas-cli` |
| macOS | `uname -m` = `x86_64` | `x86_64-apple-darwin` | `eas-cli-v0.2.0-x86_64-apple-darwin.tar.gz` | `~/.local/bin/eas-cli` |
| Windows | `$env:PROCESSOR_ARCHITECTURE` = `AMD64` | `x86_64-pc-windows-msvc` | `eas-cli-v0.2.0-x86_64-pc-windows-msvc.zip` | `%LOCALAPPDATA%\Programs\eas-cli\eas-cli.exe` |

下载地址为 `https://github.com/WalterYOO/eas-cli/releases/download/v0.2.0/<asset>`；每个资产旁还有同名
`<asset>.sha256`。Linux、Windows ARM 等没有预编译资产：不要自动 clone/构建，告知用户并给出手动构建/
安装指引（见 `README.md`）。

**2. 先询问用户，未确认不得下载**

向用户说明版本、资产 URL、SHA-256 校验和安装路径，并明确询问是否同意，例如：

> 未找到 `eas-cli`。是否从 GitHub Release 下载 `v0.2.0` 的 `<asset>`（`<url>`，SHA-256 校验）并安装到 `<install path>`？

只有在用户明确同意后才执行下一步。用户拒绝、或处于无法询问用户的无交互环境时：直接停止，不下载、
不 clone、不构建，只输出手动下载地址和安装步骤。

**3. 用户同意后：下载、校验、安装**

1. 创建临时目录，下载资产和 `<asset>.sha256`（`curl -fsSL` 或 PowerShell `Invoke-WebRequest`）；
   不要 `curl | sh` 或直接执行下载内容。
2. 先校验 SHA-256，失败立即停止并清理临时文件：
   - macOS：在临时目录执行 `shasum -a 256 -c "<asset>.sha256"`。
   - Windows：取 `.sha256` 首字段（小写），与
     `(Get-FileHash -Algorithm SHA256 <asset>).Hash.ToLower()` 比对。
3. 解压并安装到用户目录（无需 `sudo`；不要覆盖用户已有的自定义安装，除非用户同意）：
   - macOS：`tar -xzf <asset>`；`mkdir -p ~/.local/bin`；
     `install -m 755 eas-cli ~/.local/bin/eas-cli`。
   - Windows：`Expand-Archive <asset> -DestinationPath pkg`；
     `New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Programs\eas-cli"`；
     `Copy-Item pkg\eas-cli.exe "$env:LOCALAPPDATA\Programs\eas-cli\eas-cli.exe" -Force`。
4. 用安装后的绝对路径验证 `--version` 与 `--json version`，确认版本为 `0.2.0`；失败则报告错误，
   不要继续使用未验证的二进制。
5. 清理临时目录。若安装目录不在 `PATH`，本次直接用绝对路径调用；如需修改 `PATH`，单独告知用户，
   不要擅自修改 shell 配置。

## 核心模型

- **先 `sync` 再本地读**：`list`/`search`/`show`/`attachments` 仅访问本地数据、不发网络请求；未同步过会报
  `no local mailbox data ... run eas-cli sync first`。它们会打开本地 DB，可能创建父目录/数据库并初始化
  或迁移 schema；配置有效但无本地数据时会先建 DB 再退出 1（无配置时在配置加载阶段退出，不建 DB）。
  `whoami`/`version` 不依赖 DB。
- **发信必须留副本（`--bcc <自己>`）**：本服务器忽略 `SaveInSentItems=1`，发出的信不会进「已发送」，
  无法从 Sent 判断是否发出。所有真实发信（`send`、`send --reply-to`、`reply`、`draft send`）默认追加
  `--bcc <自己>`（当前账号邮箱，`eas-cli whoami` 可取；已有其它 `--bcc` 时再追加一个，不要覆盖），
  让副本回到自己的收件箱，再用 `sync` + `list -f 收件箱`/`search` 确认送达/已发出。`--dry-run` 不是
  真实发信，可带可不带；`send --eml` 与 `--bcc` 冲突，不适用此规则（原始 EML 需自带 Bcc 或另行确认）。
- **正文默认 HTML（不要写纯文本）**：发信/回复/草稿（`send`、`send --reply-to`、`reply`、`draft new`、`draft edit`）
  默认显式带 `--html`，`--body`/`--body-file` 写 HTML 正文（`<p>`、`<br>`、`<ul>/<li>`、`<a href>`、`<table>` 等），
  不要省略 `--html` 或写纯文本正文。CLI 的 `send`/`reply`/`draft new` 默认是纯文本、`draft edit` 未给
  `--html`/`--text` 时保持原类型，所以必须显式 `--html`。只有用户明确要求纯文本时才用纯文本
  （`send`/`reply` 不加 `--html`、`draft edit --text`）。`draft send` 沿用草稿本身的内容类型
  （新建/编辑时已写 HTML）；`send --eml`、`draft import` 原样透传原始 EML，不适用该规则。
- **文件夹**：默认收件箱按文件夹类型 type=2 解析（`1` 只是常见 server_id 示例，不保证固定）；
  默认不带 `-f` 即是收件箱，不要硬编码 `-f 1`。`-f/--folder` 接受显示名（如 `收件箱`、
  `垃圾邮件`）、实际 server_id（以 `folders`/本地库为准）或类型名（`inbox`/`收件箱` 无同名
  文件夹时映射到 type=2）。`sync` 每次先 FolderSync 刷新本地表；`watch` 校验监听目标只用已有
  本地表，检测到变化进入同步时才刷新；`folders` 只查询服务器，不写本地表。
- **回复**：`reply <TARGET>` 直接回复并发送；`send --reply-to <LOCAL_ID>` / `draft new --reply-to <LOCAL_ID>` 用本地 `message.id`（正整数、当前账号、非草稿，不是 seq/ServerId）自动推导 `Re:` 主题、Reply-To/From 收件人、引用正文与 `In-Reply-To`/`References`；线程头按需 MIME Fetch 单封原邮件并缓存（schema v4，`list/search/show` 不输出）。`draft edit`/`draft send` 保留 reply-origin 草稿线程头；`reply` 不接受 `--to/--cc/--subject`，需覆写用 `send --reply-to`；`--all`/`--no-quote` 需配 `--reply-to`，`--no-quote` 必须有显式正文；`draft new --reply-to` 本身算提供一个字段且允许空正文。
- **草稿**：`draft new/import/edit/send/delete` 固定操作**草稿箱（Folder Type=3）**，不使用 `-f`；草稿的
  `TARGET` 默认草稿箱内顺序序号（1 = 最新），`--id` 规则同上。`draft edit` 是替换式编辑
  （`Sync Add` 新 MIME 草稿 + `Sync Delete` 旧草稿），成功后 ServerId 会变化；详情见下方配方与
  `references/commands.md`。
- **EML 导入（P13）**：`draft import <FILE> [--fix-from]` 把原始 `.eml` 经 `Sync Add Body.Type=4`
  存入草稿箱（本地行带持久 `body_state=import-incomplete`，检测到该 sentinel 时 `draft edit`/`draft send`
  拒绝；`read`/`show`/`export`/`draft delete` 可用；本地投影缺失时按普通外部草稿处理）；
  `send --eml <FILE> [--fix-from] [--dry-run]
  [--no-save-sent]` 原样 raw MIME 发信（不重建/不重签/不加密）。两条路径都强制校验顶层 `From`
  与当前账号一致：不符/缺失/多个/非法默认 `invalid input` 退出 1（不联网/不取凭据/不建草稿/不写库）；
  `--fix-from` 是显式接受仅重写顶层 From 的修正（其余字节不变），绝不静默或交互修正。
- **顺序序号 seq**：文件夹内按 `received_at DESC, id DESC` 排名，`1` = 最新。`read`、`show`、
  `attachments`、`download`、`export`、`reply`、`mark`、`move`、`delete`、`smime show`、
  `draft edit/send/delete`
  的位置参数默认按 seq 解析；
  `list` 没有目标位置参数（`list 1` 是用法错误，退出 2），只展示 seq 列（`--id` 增加本地 id 列）。
  seq 随同步、状态变化、移动、删除而漂移——**不要跨操作缓存 seq**；脚本化优先用 `--id`
  （本地数字 message id，或当前账号内 ServerId 唯一前缀），或在同一时刻解析并操作。
- **`--id`**：在当前账号范围内解析：本地数字 message id 优先，否则当前账号内 ServerId 唯一前缀；
  忽略 `-f`；其他账号的消息视为未找到（不唯一会报错并列出候选）。同一数据目录下所有账号仍共用同一个
  SQLite 数据库，`--config` 只切换配置、不隔离 DB；使用前仍用当前账号的 `list --json` /
  `search --json` / `show --json` 核对归属，**不要**拿来源不明的缓存 id 直接做
  `mark`/`move`/`delete`/`download` 等变更或下载。
- **`--latest`**：`read --latest` / `show --latest` 取当前文件夹最新一封（seq 1）；
  `--latest --reverse` 取最旧一封（最大 seq）；不能与位置参数或 `--id` 同用。
- **读信模式（P15）**：默认 human 终端富文本；`--agent` 输出给 agent 的 schema v1 JSON（`eas-blocks-v1`）；`--open` 生成并打开本地可视化预览页；旧 `--html`/`--json`/`--html --json` 保持旧语义。`--agent` 与 `--json`/`--html`/`--open` 互斥，`--open` 与 `--json`/`--html`/`--agent` 互斥，`--allow-remote`/`--print-path` 仅配 `--open`；非法组合退出 2。字段/预览生命周期/附件边界见 `references/commands.md` 的 read 节。
- `list --reverse` 只反转展示顺序（旧→新），每行 seq 仍按由新到旧计算。
  `show <seq>` 查看 id/server_id 等元信息（不输出正文、不 Fetch、不联网、不取凭据）。

## 在线 vs 离线

| 类型 | 命令 | 说明 |
| --- | --- | --- |
| 仅本地（不发网络请求） | `whoami` `version` `list` `search` `show` `attachments` `draft delete --local` | `whoami`/`version` 不打开 DB；`list`/`search`/`show`/`attachments` 与 `draft delete --local` 需已 `sync`，打开/创建/迁移本地 DB |
| 联网 | `login` `folders` `sync` `download` `export` `send`（非 dry-run；`--reply-to` 时需 Fetch；`--eml` 实发同样联网但 dry-run 离线）`reply`（`--dry-run` 除外）`draft new`（`--reply-to` 时需 Fetch）`draft import` `draft edit/send`（`draft send --dry-run` 除外）`draft delete`（非 `--local`）`mark` `move` `delete` | 需配置账号 + 凭据（macOS Keychain / Windows Credential Manager 或 `EAS_PASSWORD`；Linux 无可用系统凭据库，需 `EAS_PASSWORD`） |
| 混合 | `read` `smime show` `watch` `certs` | 见下 |

- `read` 有两条**独立**的联网/凭据路径，且**正文阶段先执行**：
  1. 正文/HTML Fetch（ItemOperations，幂等）：
     - P15 新模式（默认 human / `--agent` / `--open`）以 HTML 为目标：非 S/MIME 与顶层 detached
       签名在 `body_html` 缺失/为空或 `html_state != full` 时，即使 `body_text` 非空也 Fetch HTML
       （`BodyPreference Type=2`）并缓存；纯文本邮件走文本路径。顶层加密/opaque signedData 使用
       权威内层 MIME，不回退外层也不发外层 Type=2；`--fetch` 对它们绕过本地 S/MIME 附件缓存重取
       p7m/p7s 后重新解密/验签（失败保留旧结果或 S/MIME 错误/warning，绝不回退外层缓存正文/HTML）。
     - 旧模式 `--html`/`--json`/`--html --json` 保持原 Fetch 行为：`--fetch` 或对应 `state != full`
       时 Fetch；已知加密邮件自动路径跳过正文/HTML Fetch 并写 `fetch_warning`/`html_fetch_warning`；
       `--html --fetch` 同时刷新纯文本与 HTML；`--html --json` 保持旧 JSON 结构。
     - 正文/HTML Fetch 失败（网络、协议/解析，以及 Fetch 期间 HTTP 401/403 映射的 `Error::Auth`）：
       不论本地有无内容都只写 warning（`fetch_warning`/`html_fetch_warning`）并退出 0；本地无内容时
       可能展示空正文或回退本地 HTML。`--fetch` 与自动 Fetch 走同一降级逻辑。
     - 凭据解析阶段 `Error::Auth` 失败（解析密码/系统凭据库，不是 Fetch 期间 HTTP 401/403）：本地有
       可展示内容（非空正文、已缓存 HTML 或本地可读 S/MIME 附件）时 warning + 退出 0；本地无内容时
       直接报错（退出 3）。
  2. S/MIME 附件/内层：**只有正文阶段通过后**才处理。检测到 `smime.p7m`/`smime.p7s` 后，若该附件本地
     `local_path` 可读则纯本地解密/验签，不取凭据、不联网；否则即使正文/HTML 已完整缓存，也会解析
     凭据并尝试 ItemOperations Fetch 附件。此阶段失败（凭据解析、Fetch——含 Fetch 期间 HTTP 401/403
     ——或身份复查错误）才降级为 `smime.status=unverified` 并带 `smime.error`，退出 0；若正文阶段
     已直接返回错误（例如凭据解析 Auth 失败且本地无可展示内容，退出 3；或目标解析/正文阶段身份
     复查失败，退出 1），不会进入附件降级。P15 解密/验签成功后解析 `InnerMime`（HTML/纯文本/内嵌
     CID/内层附件，仅内存持有）；`--open` 取未本地缓存的 CID 内嵌图也可能按需 Fetch（单图失败占位
     +warning，不阻断页面）。
  - 要严格离线/不取凭据：用 `show`/`list`/`search`/`attachments`；要用 `read` 纯本地，需确认
    正文/HTML、S/MIME 附件（以及 `--open` 所需 CID 图片）都已本地缓存（否则可能触发 Fetch 或因
    正文阶段直接错误失败）。
- `smime show`：先解析消息并按读信逻辑执行正文阶段（需要时 Fetch；Fetch 失败按读信规则降级 warning
  并继续，只有凭据解析 Auth 失败且无本地内容等正文阶段直接错误才失败、不进入 S/MIME 降级）；通过后
  S/MIME 附件本地可读时不联网，否则解析凭据并 Fetch（凭据解析、Fetch（含 Fetch 期间 401/403）或
  身份复查失败均降级 `unverified`、退出 0）。`read` 检测到 S/MIME 时也会自动走该管线。
- `watch`：先在本地校验心跳、配置和目标文件夹（需已有本地库），再取凭据联网。
- `certs`：始终解析凭据并构造 Transport；缓存全部命中时不实际发 GAL 请求；未命中或
  `--refresh` 会查 GAL。
- `send --dry-run`：不联网、不取密码、不读 pfx/证书，但仍需已配置账号（读取 config 与正文/附件
  文件并构造 MIME）。
- `reply --dry-run` / `send --reply-to ... --dry-run`：不联网、不取密码、不 Fetch 原邮件 MIME/正文、不写缓存；无缓存线程头时输出 `threading_unavailable=true` 与 warning，仍可基于本地数据构造计划（可能不完整）。`draft new --reply-to` 无 dry-run，会按需 Fetch 线程头/正文后 Sync Add。
- `send --eml --dry-run`：不联网、不取密码、不写 DB/缓存，但仍需已配置账号，会读取并校验 EML 文件
  （结构/From/顶层收件人）并构造发送计划。`draft import` 没有 dry-run。
- `draft send --dry-run`：不联网、不取密码、不构造 Transport、不读 pfx/证书、不读 SyncKey、不 Fetch
  服务器正文/附件；仍需已配置账号和本地草稿行（输出基于本地缓存字段）。`draft new/import/edit` 与
  远程 `draft delete` 在请求前需要草稿箱本地 SyncKey（缺失时先做 Sync bootstrap（`SyncKey=0`）
  取新 key；失败不改本地）；正式 `draft send` 先 `SendMail`，成功后才为删草稿读取/bootstrap SyncKey——
  SyncKey 缺失时先 bootstrap，成功则继续删除；只有 bootstrap 或后续删除失败才保留草稿并输出 warning
  （均不阻止发信、不得重跑）；`draft delete --local` 仅本地清理，不联网、不取密码、不改 SyncKey。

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
eas-cli list --reverse
eas-cli search "关键字" -f 收件箱 --unread -n 10 --json
eas-cli read 1                                 # 默认终端富文本（P15 human）
eas-cli read 1 --agent                         # 给 agent 的 schema v1 JSON（eas-blocks-v1）
eas-cli read 1 --open                          # 本地可视化预览（浏览器）
eas-cli read 1 --open --allow-remote           # 仅放行正文 HTTPS 远程图片
eas-cli read 1 --open --print-path             # 仅生成预览并输出 index.html 绝对路径
eas-cli read 1 --json                          # 旧原始 JSON
eas-cli read --latest --reverse -f 收件箱      # 最旧一封
eas-cli read 1 --html                          # 旧原始 HTML 正文
eas-cli read 1 --html --json                   # 旧组合语义，保持兼容
eas-cli read --id 62 --json                    # 当前账号内按本地 id / ServerId 前缀
eas-cli show 1 --json                          # 元信息（无正文、不联网）
```

- `list` 默认收件箱、`-n/--limit` 默认 20、`--search TEXT` 本地过滤 subject/from/body；表格同时
  显示 `#`（seq）与本地 `id`（`--id` 兼容保留为无操作）。
- `search` 关键词不能为空（纯空白由 clap 拒绝，退出 2）；匹配 subject/from/body，默认跨当前账号
  全部本地文件夹（ASCII 大小写不敏感）；`-n` 默认 20。
- `read` 默认输出 P15 终端富文本（头信息栏 → AST 正文/表格/引用/内嵌图占位 → 附件与 warnings）；
  `--agent` 单独即输出 schema v1 JSON，`--open` 生成并打开本地预览页（`--print-path` 只输出 `index.html`
  绝对路径；默认阻止远程图片/普通附件链接，预览目录含邮件内容并保留 7 天）。旧 `--html`/`--json`/
  `--html --json` 保持旧输出与旧 Fetch 语义；按旧文本输出解析的脚本改用 `--json` 或 `--agent`。
- `--agent` 关键字段：`schema_version:1`, `id`, `folder`, `server_id`, `subject`, `from`/`to`/`cc`
  （`{name,address}`，可空）, `date`（RFC3339 UTC|null）, `body:{format:"eas-blocks-v1",blocks}`
  （block types：`paragraph`/`list`/`table`/`image`/`code`，可带 `quoted:true`；table 含
  `headers`/`rows`/可选 `spans`（0-based `{row,col,rowspan,colspan}`））, `links`,
  `attachments`/`inline_images`（`{id,name,size,inline,content_id,source,index}`；
  `source=message|smime_inner`，内层附件 `id:null`、`index` 0-based）, `smime`（null 或
  `{kind,status,backend,signer,warning,error}`，不含 `body_text`）, `warnings`, `truncated`。
  兼容规则：破坏性变更升 `schema_version` 并升级 `body.format`；v1 只追加可选字段/新 block type，
  消费端忽略未知字段、跳过未知 block type。
- `--open` 生成 `<数据目录>/preview/<account_hash>/<message_id>-<server_id_hash>/`（`index.html` +
  `body.html` + `.eas-cli-preview.json` marker，S/MIME 内层附件另有 `attachment-<n>.<ext|bin>`）；
  正文用 `sandbox=""` iframe 隔离并带 CSP；默认远程图片占位阻止，`--allow-remote` 仅多放行 HTTPS 图片；
  普通 DB 附件无 `a href`，仅提示 `eas-cli download --id <message_id> <attach-id>`；内层附件只有
  MIME/扩展名/魔数三者一致的光栅类型（png/jpg/jpeg/gif/webp）可点击，其余 `.bin` 无链接。锁为
  OS 排他文件锁（最多等 30 秒，超时 exit 1），启动清理 `.tmp`/`.old` 与超过 7 天的 marker 匹配目录；
  输出成功 `opened: <path>`，失败 `preview: <path>` + warning exit 0。详细字段/上限见 `references/commands.md`。

### 附件

```bash
eas-cli attachments 1 --json                 # 先查看附件 id / file_reference
eas-cli attachments --id 62 --json
eas-cli download 1 17                        # 17 = 上面输出里的附件 id
eas-cli download 1 17 -o /tmp/file.bin --json
eas-cli export 1 -o /tmp/mail.eml --json           # 原始 MIME 导出 .eml（联网，不解密/不验签）.
```

- 第二个参数是附件本地 id 或 `file_reference`（精确/唯一前缀；可用 `attachments` 查看）。
  找不到时错误提示 `run \`eas-cli attachments --id <id>\` ...`（不列候选）；只有精确/前缀匹配歧义
  才列候选（最多 8 项）。提示中的 id 必须带 `--id`（`attachments` 位置参数按 seq 解析），排查前先
  核对当前账号归属。示例里的 `17` 只是附件 id 形态；不要直接输入 `<...>` 占位，`file_reference`
  前缀如含 shell 元字符要加引号。
- 默认保存到 `attachments/<safe_server_id>/<safe_display_name>`；重名（或清洗后同名）自动
  `-2`/`-3`。**默认目录及 server_id 子目录**要求真实目录（拒绝 symlink/junction/reparse point/
  非目录；Windows 还检查已存在的祖先目录）。显式 `-o` 自动创建父目录，拒绝 `..`、空路径、尾部
  路径分隔符（`/`，Windows 含 `\`）、非 UTF-8；其已存在的父目录（及 Windows 上已存在的祖先目录）
  在联网前同样要求真实目录，已存在目标本身不做该检查（会先备份后覆盖）。使用前确认父目录与
  已存在目标可信/在授权范围内。
- 默认重下复用 `local_path` 的条件：候选默认路径与当前 `local_path` 相同（通常此前按默认路径
  下载）；此前用 `-o` 指到默认目录之外时，下次默认下载不保证复用该路径。
- 成功取回字节后先备份（目标已存在时）→ 原子写（临时文件 + rename/replace）→ 更新 DB。DB 更新
  失败时：若覆盖旧文件，仅当当前文件仍是本次写入内容才恢复旧备份；被其他写入改变则保留当前文件
  与备份并报错；备份缺失不会先删除当前文件。本次新建文件仅在内容仍为本次写入时清理。**覆盖风险**：
  `-o` 目标已存在时会被覆盖；默认目录重下复用 `local_path` 时也会写回该文件。路径选择/备份/写入/
  回滚在锁内串行化（Unix 父目录 `flock`，非 Unix 仅进程内互斥）。使用 `-o` 前确认目标不存在或已获
  用户覆盖授权；大小与元数据不一致只给 warning。

### 发信

```bash
# 以下 --bcc 地址替换为当前账号邮箱（`eas-cli whoami` 查看），即 --bcc <自己>；正文写 HTML 并显式 --html
eas-cli send --to bob@example.com --subject "主题" --body "<p>正文</p>" --html --bcc me@example.com --dry-run
eas-cli send --to bob@example.com,carol@example.com --cc dave@example.com \
  --subject "周报" --body-file report.html --html --attach report.pdf --bcc me@example.com --dry-run
eas-cli send --to bob@example.com --subject "HTML" --body "<p><b>hi</b></p>" --html --bcc me@example.com
printf '<p>body</p>\n' | eas-cli send --to bob@example.com --subject "stdin" --body-file - --html --bcc me@example.com
```

- 必须 `--subject` + (`--body` 或 `--body-file`，二选一)；收件人至少一个（`--to/--cc/--bcc`
  可重复或用逗号分隔）；地址须为 `local@domain`，不能含空白/控制字符/`<>,`。
- `--body-file -` 读 stdin，不能与 `--pfx-password-stdin` 同用（`invalid input`，
  退出 1，不是 clap 退出 2）。
- Bcc 地址写入提交给服务器的 raw MIME `Bcc` 头供路由；**成功输出（human/JSON）、`--dry-run` 摘要
  与 MIME 摘要**只显示数量（`bcc_count` / `Bcc: (N recipients)`），不展示地址；S/MIME 内层 payload
  不含 Bcc 头。错误路径中，隐藏 Bcc（不在 To/Cc/From 中可见的 Bcc）在证书查找/校验相关错误
  （含可见收件人原因、GAL 直接错误、自身证书兜底错误）里以 `[redacted]` 替换；可见收件人的
  地址/原因仍可能正常显示。
- 真实发送前先 `--dry-run` 核对。真实发送非幂等、不自动重试；`--no-save-sent` 省略
  `SaveInSentItems=1`（本服务器上该参数不生效）。
- **真实发送默认加 `--bcc <自己>`**（当前账号邮箱）：Sent 不保存副本，只有副本回到自己收件箱后才能
  确认邮件已发出；`--bcc` 可重复，已有业务 Bcc 时再加一个自己的地址。发送后 `sync` 收件箱再按主题
  查找副本；`send --eml` 不接受 `--bcc`（与原始 EML 透传冲突）。
- **正文默认 HTML**：总是显式传 `--html`，`--body`/`--body-file` 写 HTML；只有用户明确要求纯文本时
  才省略 `--html` 或改纯文本。
- S/MIME：`--sign`、`--encrypt` 或两者同用（sign-then-encrypt）；`[smime] default_mode` 仅在未给
  这两个 flag 时生效。Windows 未配置 pfx 时可使用原生证书库身份/原生 CryptoAPI。详见
  `references/smime.md`。

### 回复（`reply` / `send --reply-to` / `draft new --reply-to`）

```bash
eas-cli send --reply-to 62 --to bob@example.com --body "<p>收到</p>" --html --bcc me@example.com   # 自动 Re: 主题/引用/线程头
eas-cli send --reply-to 62 --all --no-quote --body "<p>收到</p>" --html --bcc me@example.com
eas-cli reply 1 --body "<p>收到</p>" --html --bcc me@example.com     # 直接发送，TARGET 规则同 read/mark
eas-cli reply 1 --all --html --body "<p>收到</p>" --bcc secret@example.com --bcc me@example.com
eas-cli draft new --reply-to 62 --to bob@example.com --body "<p>回复草稿</p>" --html
# 以上 me@example.com 替换为当前账号邮箱（`eas-cli whoami`）；已有业务 Bcc 时再追加自己的地址
```

- `--reply-to` 是本地 `message.id`（非 seq/ServerId）；原邮件线程头按需 MIME Fetch 并缓存，`--dry-run` 不 Fetch。`draft new --reply-to` 的回复草稿在 `draft edit`/`draft send` 后保留线程头；不继承原邮件附件。`reply`/`send --reply-to` 自动推导收件人为空且未提供 `--bcc` 时退出 1；`draft new --reply-to` 允许空收件人/空正文。
- 真实发送同样默认带 `--bcc <自己>`（`reply`/`send --reply-to` 都支持且可重复），用于确认邮件已发出；`--dry-run` 可带可不带。
- **回复默认 HTML**：`reply`/`send --reply-to`/`draft new --reply-to` 都显式 `--html` 并写 HTML 正文（引用原文也会按 HTML 生成）；只有用户明确要求纯文本时才不加 `--html`。

### 草稿（`draft new/import/edit/send/delete`；固定草稿箱 Type=3，不用 `-f`）

```bash
eas-cli draft new --to bob@example.com --subject "草稿" --body "<p>draft body</p>" --html
eas-cli draft new --to bob@example.com --subject "HTML" --body "<p><b>hi</b></p>" --html --attach a.pdf
eas-cli draft edit 1 --subject "改后主题" --body "<p>edited body</p>" --html
eas-cli draft edit 1 --cc "" --html --no-attach
eas-cli draft send 1 --dry-run
eas-cli draft send 1 --bcc secret@example.com --bcc me@example.com  # me@example.com 替换为当前账号邮箱
eas-cli draft delete 1
```

- 草稿箱按类型 type=3 解析（不写死 server_id）；`TARGET` 默认草稿箱内顺序序号（1=最新），`--id`
  走本地 id / ServerId 唯一前缀。除 `draft send --dry-run` 外，草稿修改/正式发送/远程删除会联网
  （`draft delete --local` 仅本地清理）；`draft new/import/edit` 与远程 `draft delete` 在请求前需要
  本地 SyncKey（缺失时先做 Sync bootstrap（`SyncKey=0`）取新 key，失败不改本地）；`draft send`
  在 `SendMail` 成功后才为删草稿读取/bootstrap SyncKey（缺失时先 bootstrap；bootstrap 或删除失败仅
  导致草稿保留 + warning，不得重跑）；Drafts 同步固定 `FilterType=0`
  （`sync -f 草稿箱`/`sync --all` 都看得到旧草稿）。
- `draft send` 真实发送默认带 `--bcc <自己>`（当前账号邮箱；与已有 `--bcc` 可同时使用），否则服务器
  不存 Sent 副本、无法确认是否发出。
- **草稿正文默认 HTML**：`draft new` 与 `draft edit` 都显式 `--html` 并写 HTML 正文；`draft new` 不加
  `--html` 会存成纯文本，`draft edit` 不加 `--html`/`--text` 会保持旧类型，因此不能省略。只有用户
  明确要求纯文本时才用 `--text`/不写 `--html`。
- 外部 S/MIME 草稿（signed/encrypted 或含 `smime.p7m`/`smime.p7s` 特征）与导入的原始 EML 草稿
  （本地 `body_state=import-incomplete`）`draft edit`/`draft send` 直接拒绝（`draft delete` 可删，
  导入草稿详见下方「EML 导入」）；草稿附件始终按当前 `FileReference` 经 ItemOperations Fetch
  取字节（不信任 `local_path`），取不到则拒绝，不会静默少附件发送。
- `draft new` 至少给一个字段（`--to/--cc/--subject/--body/--body-file/--attach`）；写入走
  `Sync Add` + `Body.Type=4` 完整 MIME（不要期望 Email 字段单独写入）；`--html` 表示正文按
  `text/html` 存储（skill 规则：默认总是带 `--html` 写 HTML）。
- `draft edit` 是**替换式**：先 Add 新 MIME 草稿，成功后 Delete 旧草稿（`DeletesAsMoves=0`），
  所以成功后 **ServerId 改变**；省略字段不变，空字符串/空列表清空，`--html`/`--text` 切换类型
  （skill 规则：默认显式 `--html`，只有用户明确要求纯文本才用 `--text`），
  未给 `--attach` 保留现有附件、`--attach` 替换全部、`--no-attach` 清空；至少给一个变更参数。
  Add 成功但删旧失败时退出码 0，输出 `old_draft_deleted=false` + warning，不重试 Add；按提示手动
  `draft delete <旧> --id`。
- `draft send` 至少 1 个收件人（To/Cc/`--bcc`）；复用 `send` 的 MIME/S/MIME 管线（`--sign`/
  `--encrypt`/`--pfx`/`--pfx-pass-stdin`），`--bcc` 只本次生效且输出只显示数量；先 `SendMail`
  再永久删除草稿（删草稿前才读取/bootstrap 草稿箱 SyncKey；缺失时先 bootstrap，失败不阻止发信）。
  SendMail 成功但删草稿失败（含 SyncKey bootstrap 失败）：退出码 0、`sent=true, draft_deleted=false`
  + warning，**不要重跑 `draft send`**（会重复发信），按 warning 手动删草稿。
- `draft new/edit` 不支持 `--bcc`（EAS Sync 不回传 Bcc，无法往返）：会以 `invalid input` 拒绝并
  提示用 `draft send --bcc`。
- `draft delete` 永久删除（`DeletesAsMoves=0`，不进已删除）；服务器不向增量 Sync 回传 Delete
  事件，成功后本地直接删行。远端成功但本地删行失败时退出 0 + warning；用
  `draft delete <server_id> --id --local` 只清理本地陈旧行（不联网、不取密码、不改 SyncKey，
  `deleted=false, local_removed=true`）。Add/Delete 均非幂等、不重试；SyncKey 失效（Status=3）
  报错先 `sync -f 草稿箱`，不要盲目重试。
- 远端成功但本地写库失败或 Add 返回 ServerId 冲突（`draft new/import/edit` 的 `id=null`、`draft send/delete`
  的 warning）退出码 0，输出保留 `server_id`/远端结果 + warning；**不要重跑**
  `draft new/import/edit/send/delete`（会重复创建/发信），按 warning 里的 `sync`/`--local` 命令恢复。
  `draft send` 的 `local_removed` 表示本地草稿行是否已清理（远端删成功但本地删行失败为 false）。
- `draft send --dry-run` 只输出基于本地缓存的发送计划，不联网、不取密码、不 Fetch 服务器正文/
  附件。

### EML 导入（`draft import` / `send --eml`）

```bash
eas-cli draft import /tmp/mail.eml --json
eas-cli draft import /tmp/mail.eml --fix-from          # 显式接受只重写顶层 From
eas-cli send --eml /tmp/mail.eml --dry-run --json      # 校验/输出计划，不联网、不取凭据、不写库
eas-cli send --eml /tmp/mail.eml                       # 原样 raw SendMail，单次不重试
```

- **共同校验**：顶层 `From` 必须恰好一个合法地址（允许显示名），裸地址与当前配置账号大小写不敏感
  一致；不符/缺失/多个/非法默认 `invalid input` 退出 1，stdout 为空，stderr 给出当前账号、检测到的
  From 与 `--fix-from` 建议，此时不联网、不取凭据、不建草稿、不写库。`--fix-from` 表示显式接受修正：
  只把所有顶层 `From` 重写为单行 `From: <当前账号>`（已匹配时字节不变，`from_corrected=false`），
  其它头/正文/附件/内层 MIME/S/MIME CMS 实体逐字节保留；绝不静默修正或交互提示。文件必须是普通
  文件（拒绝 symlink/目录/设备/FIFO 与 `-` 标准输入）、非空、≤64 MiB、UTF-8/ASCII、CRLF-only、
  含 `\r\n\r\n`、顶层头块 ≤256 KiB。
- `draft import <FILE> [--fix-from]`：原始 MIME 经 `Sync Add Body.Type=4` 存入草稿箱（非幂等、不重试；
  成功后读回）；草稿箱 SyncKey/bootstrap 规则同 `draft new`。成功输出 `operation="draft_import"`、
  `id`（可为 null）、`server_id`、`bytes`、`from_corrected`、`from_original`、`from_final`、`note`、
  可选 `warning`；不输出正文与 Bcc 地址。本地行带持久 sentinel `body_state=import-incomplete`
  （对已有本地行，`sync`/读信/回复回填不会清除）：检测到该 sentinel 时 `draft edit`/`draft send`
  拒绝（会重建 MIME、非字节保真），请用 `send --eml`/`export`/其它客户端；`draft delete`/`read`/`show`/
  `export` 可用；本地投影缺失（换机/新 DB、`draft delete --local` 后）按普通外部草稿处理，不在保护范围。
  没有 dry-run。
- `send --eml <FILE> [--fix-from] [--dry-run] [--no-save-sent]`：`--eml` 与 `--to/--cc/--bcc/
  --subject/--reply-to/--all/--no-quote/--body/--body-file/--html/--attach/--sign/--encrypt/--pfx/
  --pfx-pass-stdin` 冲突（clap 退出 2）；`--fix-from` 仅配 `--eml` 可用（否则 clap 退出 2）。收件人
  只取最终 MIME 顶层 `To`/`Cc`/`Bcc`（任一非法项或三者为空退出 1），不修改收件人头、不重签/加密。
  `--dry-run` 零网络/零凭据/零 DB/缓存写入（仍需配置账号与可读文件）；正式发送经 raw `SendMail`
  单次不重试（网络错误退出 4 并提示可能已被服务器受理）。输出沿用 send 结构并增加 `from_corrected`/
  `from_original`/`from_final`（按需 `attachments_unknown`、`warning`）；Bcc 只显示数量，不输出地址/正文。
- 已知服务器行为（`send --eml` 输出 warning）：raw SendMail 总改写 Message-ID、缺失 Date 补当前时间、
  重复原 Message-ID 可能静默不送达、投递时剥离 Bcc 头、原 DKIM 头保留但不可假定仍有效、大邮件耗时
  较长、HTTP 200 不保证送达；`draft import` 存储字节保真但不保存可安全重建的 MIME 语义。

### 状态变更（本地校验 → 联网 → 本地更新；失败/不确定时先 sync 核对）

```bash
eas-cli mark 1 --read
eas-cli mark 1 --unread
eas-cli move 1 垃圾邮件
eas-cli delete 1
eas-cli delete 1 --permanent
```

- 失败/结果不确定时按三类处理：
  1. **明确拒绝**：仅请求前本地校验失败，或可信的失败 Status（Sync 整体/逐项失败 Status、MoveItems
     `Status != 3`）；本地邮件状态与 SyncKey 不变，服务器未执行。
  2. **结果不确定**：网络错误/超时、响应异常/解析失败、响应校验不通过（缺响应项、缺/空 SyncKey、
     `SrcMsgId` 不匹配等）——服务器**可能已执行**。本地 `list`/`show` 只读本地缓存，不能证明服务器
     未执行；`mark`/`move`/`delete` 均非幂等且不自动重试，**不要直接重试**；优先 `sync` 相关文件夹，
     必要时用其他可信客户端核实。
  3. **服务器成功但本地 DB 更新失败**：命令可能退出 1，但服务器已生效。`mark`/`delete` 的 SyncKey
     与消息状态/删除/relocate 在同一 SQLite 事务原子提交，失败整体回滚（不会只提交 SyncKey 或只
     更新消息）；`move` 的 relocate 也是单事务。仍应 `sync` 核对，不要直接重复变更。
- `mark` 必须二选一 `--read`/`--unread`；`mark`/`delete` 需要本地 SyncKey（先 `sync`）。
- `move` 目标必须是本地已知邮件文件夹（先 `sync` 刷新文件夹表）、邮件类且不能是当前文件夹；成功后
  本地原地 relocate（保留正文/附件/`local_path`），`local_update` 为 `moved` 或 `merged`。服务器
  不下发 Sync 变更事件（已知限制）。
- `delete` 默认移入已删除（`DeletesAsMoves=1`）；`--permanent` 永久删除、不可恢复；`local_update`
  为 `relocated`/`merged`/`deleted`。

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
- 建议在 tmux / 后台 / 独立终端运行；Unix Ctrl-C/SIGINT 退出 130、SIGTERM 143；Windows 上
  `watch` 未安装全局控制台处理器，Ctrl-C/Ctrl-Break 采用平台默认控制台终止状态（不保证 130；
  Windows 无 SIGTERM）。
- 限制：Ping 使用非幂等请求，HTTP 5xx 直接失败（退出码 5，不无限重试）；仅 `Error::Network`
  指数退避（2s→30s，`--once` 不重试）；本轮**实际同步文件夹数为 0**（`synced == 0`，含 Status=2
  但只有未监听/重复 folder id）时循环模式短退避 1s，`--once` 输出 `no_changes` 并退出 0。`Status=5`
  为心跳非法（退出 5），错误含合法范围；服务端建议值可能缺省，不保证总有 `server suggests...`。
  未监听的变更 folder id 只警告一次并忽略。

### 证书

```bash
eas-cli certs bob@example.com --json
eas-cli certs alice@example.com bob@example.com --refresh
```

默认缓存优先（命中保留原 `cert_cache.source`，可能是 `manual`/`signed_mail` 等；不限于 `gal`/`pfx`），
未命中查 GAL 并写缓存（source `gal`）；`--refresh` 强制重查。自身证书兜底为 `pfx`（Windows 未配置
pfx 时可为 `windows_store`，不写缓存）。有缺失证书时先打印结果（`--json` 也会输出数组），再以退出码
1 报错（stderr 列出原因）。详见 `references/smime.md`。

## 输出与退出码

- 默认 human 输出；`--json` 输出 pretty JSON 到 stdout（`watch --json` 例外：NDJSON 单行）。
- 错误与输出通道的规则与例外：
  - 常规错误写 stderr，格式 `eas-cli: <category>: ...`；clap 用法错误（退出 2）格式是
    `error: ...`，**可能**附 `Usage: ...`（不保证总有）。
  - stderr 不只错误：进度、提示、警告也写 stderr（如 `read` 的 `eas-cli: warning: ...`、
    `watch` 进度/`warning:`、`sync` 进度）。
  - 出错时 stdout 通常为空，例外：`certs` 缺失证书会先输出结果（含完整 JSON）再 stderr 报错
    （退出 1）；流式 `watch --json` 先输出 `started` 后再失败（如首次 Ping 网络错误退出 4），
    脚本必须同时检查退出码和已输出事件。
  - human 模式 `sync` 的摘要与 `max_pages` 警告写 stdout（`--quiet` 会一并抑制；`--json` 看
    `hit_max_pages` 字段）。
- 退出码：
  - `0` 成功（含部分降级：正文/HTML Fetch 失败——含 Fetch 期间 HTTP 401/403，无论本地有无内容——以及凭据解析 Auth 失败但本地有可展示内容时：warning + 退出 0；正文阶段通过后的 S/MIME 失败/身份复查错误返回 `unverified` + `error`；`--once` 无变化）。
  - `1` 一般/配置/输入/数据库错误（未登录、非法 target、缺本地数据、语义校验失败如 heartbeat 越界、无收件人、`--pfx-password-stdin` 与 `--body-file -` 同用；目标解析/正文阶段及 `download` 的身份复查失败）。
  - `2` 用法错误（clap：未知子命令、缺必填参数、冲突参数如 `-f`+`--all`、空 search query）。
  - `3` 认证失败（Keychain / Windows Credential Manager 无凭据或读取失败、HTTP 401/403；Linux/其他非 Windows 非 macOS 无可用系统凭据库，未设 `EAS_PASSWORD` 也归此类）。**例外**：`read`/`smime show` 正文/HTML Fetch 期间的 HTTP 401/403 被降级为 warning + 退出 0（`fetch_warning`/`html_fetch_warning`）；S/MIME 附件阶段的凭据/Fetch 失败（含 Fetch 期间 401/403）在正文阶段通过后降级为 `unverified` + `error`、退出 0；凭据解析阶段 Auth 失败在本地无可展示内容时仍退出 3。
  - `4` 网络错误（连接失败/超时耗尽）。
  - `5` 协议/服务器 Status/WBXML 错误（含 HTTP 5xx、3xx 重定向、Sync/ItemOperations Status 非成功）。
  - `130`/`143` 被 SIGINT/SIGTERM 中断（Unix）；Windows 仅交互式 `login` 密码读取注册了控制台
    处理器，Ctrl-C/Ctrl-Break 会恢复回显并以 `130` 退出（无 SIGTERM）；`watch` 等其他命令未安装
    全局处理器，中断采用平台默认控制台终止状态（不保证 `130`）。
- JSON 形状速查（字段细节见 `references/commands.md`）：`list` = `[{seq, ...message}]`；
  `search` = `[{...message, folder_server_id, folder_name}]`；`show` = 对象；`read`（旧 `--json`）=
  message 字段 + 额外 HTML/fetch/smime 字段；`read --agent` = schema v1（见上，含
  `schema_version/body.format/blocks/attachments/inline_images/smime/warnings/truncated`）；`read --open`
  输出 `opened:`/`preview:` 行（`--print-path` 仅一行路径）；`attachments` = `[attachment]`；
  `download` = 对象；`sync` = `{folders, elapsed_ms}`；`folders` = `[folder row]`；`send` =
  `{sent, dry_run, ...}`；`mark`/`move`/`delete` = 对象；`certs` = `[{email, ..., error?}]`；
  `smime show` = `{message, smime, fetched, fetch_warning}`。
- 脚本使用建议：检查退出码，解析 `--json`，不要解析 human 表格；不要把 stderr 当成功数据。

## 安全与确认边界

- **凭据**：macOS 用原生 Security framework 通用密码项（service `eas-cli`，account 为邮箱），
  不经过外部 `security` CLI 或命令行参数，支持长 UTF-8/换行与更新语义；Windows 用 Credential Manager
  通用凭据（TargetName `eas-cli:<email>`）。Linux/其他非 Windows 非 macOS 无可用系统凭据库（占位后端
  读取固定失败、写入报仅 macOS 可用），需设置 `EAS_PASSWORD`。`EAS_PASSWORD` 非空时临时覆盖，供脚本/测试。
  非交互登录用
  `eas-cli login --email you@example.com --server mail.example.com --password-stdin`
  （密码只从 stdin 第一行读）。**不要由你**把密码写进命令行参数、日志、文件、提交或回复；不读取
  用户的密码库/密码笔记；不自行打开或导出 `.pfx`/`.p12`/私钥文件。pfx 密码只经
  `[smime] pfx_password_env` 指定的环境变量（默认 `EAS_PFX_PASSWORD`）或
  `--pfx-password-stdin` 传给子进程；不要在命令行内联设置 `EAS_PFX_PASSWORD` 等变量为值
  （会覆盖已有环境变量并进入 shell 历史），预先在环境中设置或走 stdin。`security cms` 仅用于 macOS
  未配置 pfx 时的 S/MIME 收信，不是登录凭据路径。
- **外发/破坏性操作**：真实 `send`、`delete --permanent`、批量 `move`/`delete`/`mark` 前先向用户
  确认（除非用户已明确要求）；发信前先用 `--dry-run` 核对。`delete` 默认进已删除，`--permanent`
  不可恢复。
- **EML 导入/原样发信**：`draft import` / `send --eml` 的顶层 From 校验失败默认拒绝；`--fix-from`
  会改写顶层 From（其余字节不变），仅在用户确认接受该修正时使用，不要静默加上。输出不展示正文与
  Bcc 地址（Bcc 只给数量）。
- **输入校验**：`--server` 必须是裸主机名（不带 `https://`、端口或路径）；`--email` 必须为
  `local@domain`；非法输入在联网前报错（退出码 1）。
- **隐私**：不要把真实邮箱内容、地址、凭据写进仓库或临时文件；演练用隔离 `HOME`（Linux 同时隔离
  `XDG_DATA_HOME`；Windows 为 `USERPROFILE`/`APPDATA`/`LOCALAPPDATA`）/`--config` 和合成数据。
  不要把解密后的私密邮件内容或
  凭据写入日志、提交或共享位置（除非用户明确要求并知情）。
- **失败 stderr 脱敏**：`send` 证书查找/校验相关错误中的隐藏 Bcc 地址（不在 To/Cc/From 中）会替换
  为 `[redacted]`；可见收件人地址/原因仍可能出现在 stderr 中。向用户汇报时按需最小化地址，不要
  把原始 stderr 无谓地扩散到共享位置。

## 已知限制/易错点（详见 `references/troubleshooting.md`）

- `SaveInSentItems=1` 在本服务器不生效：发出的信不会自动出现在「已发送」；因此 skill 规则要求真实发信
  默认加 `--bcc <自己>`（当前账号邮箱）留副本到收件箱，再用 `sync` + `list`/`search` 确认（`send --eml` 例外）。
- `move` 后服务器不下发 Sync 变更事件，本地即时 relocate；其他客户端/全量同步前可能不一致。
- 签名邮件 `smime.p7s` 为 opaque signedData（内嵌 eContent）时以 eContent 正文为权威（不回退缓存
  正文/HTML）；detached 签名因 EAS `Body` 不是原始签名 MIME，验签可能返回 `verification_failed`
  （不会冒充 valid）。P15 默认/`--agent`/`--open` 对加密与 opaque signedData 使用解析后的内层
  MIME（HTML/纯文本/CID/内层附件），旧 `--html`/`--json` 仍按旧 `smime`/`body_text` 输出。
- macOS 未配置 pfx 时 `security cms` 走登录钥匙串可能弹授权框（锁屏/无人值守会等待）；Windows
  未配置 pfx 时原生证书库可能触发智能卡/PIN 提示；Linux/其他非 Windows 非 macOS 无 macOS 登录钥匙串
  或 Windows 证书库，需用 `EAS_PASSWORD` + 显式 `[smime] pfx_path` + OpenSSL，未配置 pfx 时不能解密/签名。
  自动化建议 `[smime] pfx_path` + 预先在环境中设置密码（不要在命令行内联赋值）。Windows 原生解密/验签/签名
  不依赖 openssl，但证书元数据解析（`certs`、加密收件人校验）仍需 `openssl x509`。
- `certs` 全缓存命中仍需要配置/凭据与 Transport 构造（虽不发请求）。
- `watch` 的 Ping HTTP 5xx 不重试直接失败；只有网络错误才退避重试；`Status=5` 的
  `server suggests...` 可能缺省；`--once` 在 `synced == 0`（含 Status=2 仅未监听变化）时输出
  `no_changes` 并退出 0。
- 读信展示：默认 `read` 已是 P15 终端富文本（旧脚本勿解析默认 human 文本，改用 `--json` 旧字段或
  `--agent` 结构化 JSON）；`--html` 仍只输出原始 HTML 片段。`--open` 预览默认阻止远程图片且普通
  DB 附件无链接；预览目录含邮件内容（启动清理 7 天保留期，可手动删除）。S/MIME 内层附件仅在
  `--agent`（`source:"smime_inner"`）与 `--open` 预览目录可见，`download` 暂不寻址内层附件。
- 数据库 schema v1→v2 自动迁移（新增 `body_html`/`html_state`，旧数据保留）；v2→v3 自动迁移
  （新增 `body_is_html`，旧数据保留）；v3→v4 自动迁移（新增 4 个可空线程头缓存列，旧数据保留）；
  本地命令打开 DB 时可能创建/迁移 schema。
- **草稿**：`draft edit` 替换式编辑后 ServerId 变化；多客户端并发编辑为 last-write-wins；
  `draft new/edit` 拒绝 `--bcc`（服务器不回传）；HTML/纯文本原生类型不可由 Sync Body.Type 判定
  （本地 `body_is_html` 或 Fetch Type 1/2 差异）；Sync 截断的正文在 `draft send/edit` 时按需 Fetch
  全文；服务器草稿默认 `Read=1`；外部 S/MIME 草稿不支持编辑/发送；`draft delete --local` 只清
  本地行，不删远端。
- **EML 导入（P13）**：`draft import` / `send --eml` 都强制顶层 From 与当前账号一致（不符/缺失/
  多个/非法 `invalid input` 退出 1；`--fix-from` 才仅重写顶层 From，其余字节不变）；文件须普通
  文件、非空、≤64 MiB、UTF-8/ASCII、CRLF-only、含 `\r\n\r\n`、头块 ≤256 KiB，不支持 `-` stdin。
  导入草稿带持久 `body_state=import-incomplete`，检测到该 sentinel 时 `draft edit`/`draft send`
  拒绝（本地投影缺失时按普通外部草稿处理）；检查原始存储用 `export`，发原文件用 `send --eml`。
  raw SendMail 的服务器行为（Message-ID 改写、缺失
  Date 补全、重复 Message-ID 可能静默不送达、投递剥 Bcc、DKIM 不保证、大邮件耗时、HTTP 200 不
  保证送达）仅 warning 提示；Bcc 独立性未验证，非 UTF-8/8bit 历史 MIME 拒绝；不规范签名 MIME
  经服务器可能被规范化而破坏验签。
- **`--id` 与共享 DB**：同一数据目录所有账号共享 DB，`--config` 不隔离；`--id` 在当前账号范围解析
  （忽略 `-f`，其他账号视为未找到）；先用当前账号 `list`/`search`/`show` 确认归属，不要拿来源
  不明的缓存 id 直接变更/下载。
- **回复线程头**：`Message-ID`/`In-Reply-To`/`References`/`Reply-To` 不在普通 Sync 字段中；需要时按需 MIME Fetch 单封原邮件（响应可能数百 KB，`TruncationSize` 不生效），缓存 4 列。失败时 Fetch/校验错误先于 SendMail/Sync Add，不产生发送/草稿副作用。外部客户端草稿无法恢复原邮件 id/线程头；`draft edit/send` 对 reply-origin 草稿输出固定 7 个回复字段，普通草稿不变。
- **Bcc 错误脱敏**：`send` 的证书查找/校验相关错误会隐藏 Bcc（`[redacted]`），但可见收件人地址/
  原因仍可能显示；向用户汇报时按需最小化地址。
- **`read` 的离线条件**：正文/HTML 阶段先执行且可能与 S/MIME 附件 Fetch 独立；P15 默认/`--agent`/
  `--open` 在 HTML 缺失/不完整时即使 `body_text` 非空也会 Fetch HTML（`--open` 还可能按需 Fetch
  CID 内嵌图），旧 `--html`/`--json` 保持旧条件。缺本地可读 `smime.p7m`/`p7s` 时即使正文/HTML 已
  `full` 仍可能解析凭据并 Fetch（仅正文阶段通过后才可能降级 `unverified`、退出 0；正文/HTML Fetch
  失败——含 Fetch 期间 401/403——一律降级 warning + 退出 0，而凭据解析 Auth 失败且本地无可展示内容
  这类正文阶段直接错误会退出 3、不进入附件降级）；严格离线用 `show`/`list`/`search`/`attachments`。
- **默认收件箱不固定 server_id**：省略 `-f` 按 type=2 解析（`1` 只是常见示例）；不要硬编码
  `-f 1`。
- **跨平台路径/凭据**：官方完整支持 macOS / Windows；Linux 仅有限路径可用（`EAS_PASSWORD` +
  显式 `[smime] pfx_path` + OpenSSL，无可用系统凭据库，未配置 pfx 不能用 macOS 登录钥匙串/`security cms`）。
  配置 macOS/Linux `~/.config/eas-cli/config.toml`、Windows `%APPDATA%\eas-cli\config.toml`（兼容 legacy）；
  数据 macOS `~/Library/Application Support/eas-cli`、Windows `%LOCALAPPDATA%\eas-cli`（其他 Unix 用
  `dirs::data_dir()/eas-cli`，Linux 下取 `XDG_DATA_HOME` 或 `$HOME/.local/share`）；`--config` 只切配置不切 DB。
- **状态变更不确定**：网络/超时/响应异常/响应校验失败不要凭本地 `list`/`show` 判断未执行或直接
  重试；先 `sync` 相关文件夹，必要时用其他可信客户端核实。
- 常见错误：未登录/配置缺失（退出 1，先 `login`）；认证失败（退出 3）；本地无缓存（先 `sync`）；
  `mark`/`delete` 缺本地 SyncKey（先 `sync`）；seq 漂移（改用 `--id` 或重新 `list`/`show`）；
  seq 越界是 `configuration error`（退出 1）；用法错误（退出 2，看 `--help`）。
