# Changelog

本项目的所有重要变更都记录在此文件中。

格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

## [0.2.0] - 2026-12-24

### 新增

- 发布与安装：新增 GitHub Actions Release workflow（tag 与 `Cargo.toml` 版本一致时构建并发布 macOS arm64/x86_64、Windows x64 预编译资产及 SHA-256）；skill 在未找到 `eas-cli` 时先询问用户，确认后从 GitHub Release 下载安装，不再要求 clone/编译。
- 读信展示与本地预览（P15）：
  - 默认 human 改为终端富文本（AST：段落/列表/表格/引用/代码/链接/内嵌图占位，ANSI 仅 TTY 且受 `NO_COLOR` 控制，输出前净化控制字符与 ESC/CSI/OSC）；新增 `--agent` 输出稳定结构 JSON `eas-blocks-v1`（schema v1，`paragraph/list/table/image/code` blocks、`links`、`attachments`、`inline_images`、独立 `smime` 投影、`warnings`、`truncated`）；新增 `--open` 生成 `<数据目录>/preview/...` 并在浏览器打开（头栏 + iframe `sandbox=""` + CSP + DOM/CSS allowlist 净化，默认拦截远程图片 `data-eas-remote-src`，`--allow-remote` 仅放行 HTTPS；内嵌 CID 图片需魔数识别并受数量/体积上限约束，普通附件 fail-closed 无链接，S/MIME 内层附件三校验 raster 图片可点击，其余写 `.bin`）。兼容矩阵：`--agent` 与 `--json/--html/--open` 互斥，`--open` 与 `--json/--agent/--html` 互斥，`--allow-remote/--print-path` 需配 `--open`；旧 `--html`/`--json`/`--html --json` 语义保留。
  - P15 模式 HTML Fetch 策略：非 S/MIME 与顶层 detached 在 `body_html` 缺失/为空或 `html_state != full` 时即使 `body_text` 非空也 Fetch HTML；顶层加密/opaque signedData 使用权威内层 `InnerMime`（HTML/纯文本/CID/内层附件，仅内存、深度/数量/64 MiB 上限），不构造外层 Type=2，失败也不回退外层缓存正文/HTML；`--fetch` 对非 S/MIME/detached 强制重取外层，对加密/opaque 绕过本地缓存重取 p7m/opaque p7s；旧模式行为不变。
  - 预览生命周期与安全：原子临时目录/替换/回滚、持久锁文件 + OS 排他锁（30 秒超时 exit 1）、启动清理 stale `.tmp`/`.old` 与 7 天过期目录（marker 校验）、Unix 0700/0600 / Windows 受保护 DACL 并拒绝 reparse point；浏览器启动成功 `opened: <path>`，失败 `preview: <path>` + warning exit 0，`--print-path` 仅打印绝对路径；`download` 不寻址 S/MIME 内层附件。
  - 文档同步：README、`skills/eas-cli/SKILL.md`、`references/commands.md` / `smime.md` / `troubleshooting.md` 补充 P15 模式、schema、Fetch 策略、预览安全与排障说明。
- 回复功能（P14b）：
  - 新增 `eas-cli reply <TARGET>`（直接回复并发送）与 `send --reply-to <LOCAL_ID>` / `draft new --reply-to <LOCAL_ID>`（按本地 `message.id` 自动推导 `Re:` 主题、Reply-To/From 收件人、引用正文与 `In-Reply-To`/`References`）；`--all`、`--no-quote`、S/MIME、附件与显式覆盖（含显式空串）支持；`reply` 不接受 `--to/--cc/--subject`（需覆写用 `send --reply-to`）。
  - 原邮件线程头不在 Sync 字段中：需要时按需 ItemOperations MIME Fetch 单封原邮件（`AirSync:MIMESupport=2` + `BodyPreference Type=4`，`TruncationSize=500_000`；响应严格 Status/Type/UTF-8/头体分隔校验，64 MiB 限长读取且不回显响应内容），缓存到 schema v4 的 `internet_message_id`/`in_reply_to`/`references_header`/`reply_to_addr` 四列（v3→v4 自动幂等迁移；sync upsert 保留；`list/search/show` 不输出）。`--dry-run` 零网络/零凭据/零缓存写入，并输出 `threading_unavailable`/warnings。
  - 共享地址解析器（引号逗号、转义引号、显示名逗号、大小写保持；group/注释非法）；自动推导跳过非法项并 warning，显式地址非法退出 1；`send`/`draft new` 的 `--to/--cc/--bcc` 与 `reply --bcc` 取消逗号 delimiter。Reply-To 需唯一合法，否则回退 From；引用正文纯文本/HTML 精确格式，尾部空白行清理。
  - `draft new --reply-to` 写入并保留 reply-origin 草稿线程头（`draft edit` 继承、`draft send` 重建 MIME 保留）；`reply`/`send --reply-to`/`draft new --reply-to`/reply-origin 草稿输出固定 7 个回复 JSON 字段；普通草稿与无 `--reply-to` 输出保持旧格式。S/MIME 外层与内层都保留线程头。
  - 文档同步：README、`skills/eas-cli/SKILL.md`、`references/commands.md` 补充回复用法、限制与字段说明。
- EML 导出（P12b）：`eas-cli export <TARGET> [-f FOLDER] [--id] [-o PATH] [--json]` 通过
  `ItemOperations Fetch`（`BodyPreference Type=4` + `AirSync:MIMESupport=2`）取回完整原始
  RFC822 MIME 并写出 `.eml`；默认路径 `<数据目录>/eml/<safe_account>-<account_id>/<safe_server_id>.eml`
  不覆盖（`-2`/`-3` 后缀，平台大小写/Unicode 规范化碰撞），`-o` 原子替换；严格 WBXML/字节保真、
  `EstimatedDataSize`/`Truncated`/`Type=4` 校验、私密目录/文件与失败清理；不写业务表、不缓存
  原始 MIME、不打印 MIME/响应片段。
- 草稿功能（P11b）：
  - 新增 `eas-cli draft new/edit/send/delete`，固定操作草稿箱（Folder Type=3，不写死 server_id），`TARGET` 默认草稿箱顺序序号、`--id` 按本地 id/ServerId 前缀解析。
  - 草稿写入采用 EAS 12.0 实测可用方式：`Sync Add` + `AirSyncBase.Body{Type=4}` 完整 RFC 822 MIME（`ClientId` 回显匹配、严格校验整体/逐项 Status 与 SyncKey，失效 SyncKey 不重放 Add）；支持纯文本/HTML 正文与 `multipart/mixed` 附件；`draft new/edit` 不支持 `--bcc`（服务器不回传），`draft send --bcc` 仅本次生效且输出只显示数量。
  - `draft edit` 为替换式编辑（`Sync Change` 对草稿内容不生效）：`Sync Add` 新 MIME 草稿 + `Sync Delete` 旧草稿（`DeletesAsMoves=0` 永久删除），ServerId 会变化；省略字段不变、空值清空、`--html/--text` 切换类型、`--attach/--no-attach` 管理附件；Add 成功但删旧失败退出 0 并输出 `old_draft_deleted=false` + warning，不重试 Add。
  - `draft send` 复用 SendMail / MIME / S/MIME 管线（`--sign/--encrypt/--pfx/--pfx-pass-stdin`、`[smime] default_mode`、`--dry-run`），发送前校验至少 1 个收件人，SendMail 成功后永久删除草稿；SendMail 成功但删草稿失败退出 0 并输出 `sent=true, draft_deleted=false` + warning，绝不重试 SendMail。
  - `draft delete` 永久删除草稿（不回传增量 Sync Delete 事件，成功后本地直接删行）；新增 `--local` 仅清理远端已删后的本地陈旧行（不联网/不取密码/不改 SyncKey）。
  - Drafts 同步固定 `FilterType=0`；正文截断时按需 ItemOperations Fetch 全文；schema v3 新增 `message.body_is_html`（v2→v3 自动迁移，保留旧数据），HTML/纯文本原生类型由本地记录或 Fetch Type 1/2 差异判断。
  - 审查整改（Codex 五轮复审）：草稿附件强制绑定 FileReference/按需 Fetch（缺失/变化不静默丢附件）、Fetch/Sync 响应严格校验与缓存一致性、Add 返回 ServerId 冲突保护、S/MIME 草稿拒绝编辑/发送、显示名地址与 inline/Content-ID 保留、本地 DB 部分失败保留远端结果并输出恢复命令（`id=null`/warning）、敏感参数与 HTTP 回显脱敏、`--pfx-pass-stdin` 参数名修正；Sync 带正文时无条件失效 HTML 缓存、Add 后所有本地读取/冲突统一部分成功退出 0、Fetch Type=2 空 Data 不再清空正文（按纯文本处理）、`draft send` 输出 `local_removed`、Add 后读回保留本次已知草稿正文原生类型、短正文/短行服务端回显整段脱敏；承载邮件/草稿正文的 SendMail、Sync Add/Delete 与 ResolveRecipients 不再回显服务端响应体摘要，3xx 也不回显 `Location`，服务层脱敏覆盖控制字符归一化、长串截断前缀与 HTML 实体转义。
  - 文档同步：README、`skills/eas-cli/SKILL.md` 与 `references/commands.md` / `troubleshooting.md` 补充草稿用法与限制。

### 验证

- 2026-12-24 真实环境验收（P15，macOS，main `90b00b2`）：抽样普通 HTML（表格/合并 spans、内嵌图）、HTML-only、纯文本、S/MIME 加密（HTML+内嵌图+普通内层附件）与 detached 签名邮件；默认 human 富文本/CJK 表格/卡片降级/内嵌图占位、`--agent` schema v1（表格/spans/附件对象/`smime` 投影）、`--open` 头栏+CSP+sandbox iframe+远程图片默认拦截与 `--allow-remote` 仅 HTTPS+内层附件安全名、`opened:`/`preview:` 降级、锁 30s 超时、`--fetch` 与旧 `--html`/`--json`/`--html --json` 回归、非法组合 exit 2 均通过；Chrome headless 截图与 Safari 打开验证；预览目录与临时产物已清理、无真实邮件内容/凭据入库。观察：S/MIME 内层 RFC 2047 编码附件文件名在 `--agent`/`--open` 保留原始编码（非阻塞）。详见 `docs/eas-notes.md`「P15 主控真实环境验收」。
- 2026-12-24 Windows 兼容验收（P15，4090-1wt Windows 11 Pro，当前 main `609d9fa`）：离线 `cargo fmt --all -- --check`、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --offline --locked`、`cargo build --release --offline --locked`、`cargo test --offline --locked`（单元 925 + CLI 28）全通过（Strawberry OpenSSL 需 `OPENSSL_CONF=NUL`）；修复 Windows 受保护 DACL `D:PAI` 校验、临时文件/清理句柄权限、相对根句柄重命名（`NtSetInformationFile`）及 detached 验签测试路径（`609d9fa`）。真机验证 `--open --print-path`、预览目录 ACL/marker/无 `.tmp`/`.old` 残留、`ShellExecuteW` 拉起 Chrome、默认/`--agent` 输出及无凭据降级 exit 0；用户交互桌面执行 `read 6 --open`/`--allow-remote`/`--agent`、`read 14 --agent`、`--print-path`，主控复核在线预览 `body.html` 245173 B、内嵌 `data:image/` 图片、无 script/iframe、CSP/iframe sandbox 完整。限制：Windows `CurrentUser\My` 为空，S/MIME 加密邮件未在本机解密验收；临时目录/预览/浏览器进程已清理。详见 `docs/eas-notes.md`「P15 Windows 兼容验收」。
- 2026-12-24 Windows 兼容验收（P11，4090-1wt Windows 11 Pro，当前 main `0c7529b`）：离线 `cargo fmt --all -- --check`、`cargo build --offline --locked`、`cargo test --offline --locked`（838 单元 + 25 CLI）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全通过；真实 release 自发自收验证 Windows 绝对路径附件 `draft new` → sync/read → 替换式 `draft edit`（保留附件）→ `draft delete`、HTML 草稿 sync/read `html_state=full` → 删除、`draft send` → 回读测试信并 `--permanent` 清理；`search P11win` 为空、Trash 0，测试草稿/邮件无残留。共用 Windows 修复（debug 主线程栈、测试路径、`smime_windows` cfg）见 `fe1dc74`。
- 2026-12-24 Windows 兼容验收（P14，4090-1wt Windows 11 Pro）：离线 `cargo fmt --all -- --check`、`cargo test --offline --locked`（838 单元 + 25 CLI）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --offline --locked`、`cargo build --release --offline --locked` 全通过；真实自发自收验证 `reply --dry-run`、`send --reply-to`、`draft new --reply-to` → `draft edit` → `draft send`、`reply` 真发（显式 Bcc 自身）的 MIME 线程头均正确，测试邮件清理无残留；同时修复既有 Windows 调试构建栈溢出（`build.rs` 设置 8 MiB 主线程栈）、测试夹具 `/tmp` 绝对路径与 `smime_windows` 未使用函数告警。
- 2026-12-24 真实环境验收（P14c，自发自收）：`reply --dry-run`（未缓存/已缓存线程头）通过；`send --reply-to` / `draft new --reply-to` → `draft edit` → `draft send` 回读原始 MIME 确认 `In-Reply-To`/`References` 符合算法；`--sign`/`--encrypt` S/MIME 路径外层与内层均保留线程头；测试邮件永久清理、草稿箱基线不变、无 `P14c` 残留；`reply` 真发未执行（无第二个自有地址）。
- 2026-12-24 离线（P14b，合并 main 后）：Codex 六轮只读审查通过；`cargo fmt --all -- --check`、`cargo test --offline --locked`（851 passed）、`cargo clippy --offline --locked --all-targets -- -D warnings`（既有 unused dependency 提示）通过；分支阶段 `cargo build --offline --locked`、`cargo build --release --offline --locked` 通过。P14c 真实环境自发自收验收已通过（见下方 2026-12-24 P14c 行）。
- 2026-12-23 真实环境验收（P11c，自发自收）：`draft new` 纯文本/HTML、替换式 `draft edit`、`draft send`（收件箱收到、草稿删除、永久清理测试信）、`draft delete`（含短正文 `"x"` 与 HTML 草稿）全链通过；草稿箱基线 7 封且 server_id 集合不变，Drafts/Inbox/Sent/Trash 无 `P11c` 测试残留；`draft` 子命令帮助与 `skills/eas-cli/SKILL.md`、`skills/eas-cli/references/commands.md` 一致。可选 `--sign/--encrypt` 未实测（未配置 S/MIME 身份），详见 `docs/eas-notes.md`。
- 2026-12-23 离线（P11b，五轮审查整改后；合并 main 的 P12b 后复跑）：`cargo fmt --all -- --check`、`cargo build --offline --locked`、`cargo test --offline --locked`（P11b 分支单元 625 + CLI 12；合并后单元 667 + CLI 19 通过）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿。

## [0.1.2] - 2026-12-23

### 新增

- Windows 平台支持（P10，本地验证通过；GitHub Actions 远端待首次 push 后确认）：
  - `terminal` / `secure_fs` 分平台实现，Windows 支持控制台隐藏输入、Ctrl-C 退出码 130、临时文件/目录在创建时直接应用受保护 DACL（当前用户/SYSTEM/Administrators，目录 ACE 带 OI/CI 继承并以句柄级收紧）与重命名替换；附件文件名统一应用 Windows 非法字符、保留设备名、结尾点/空格与大小写不敏感冲突规则，并拒绝目标目录（含显式 `-o` 父目录）及祖先目录中的 reparse point/junction。
  - 配置路径双支持：`%APPDATA%\eas-cli\config.toml`（canonical）与 `%USERPROFILE%\.config\eas-cli\config.toml`（兼容），`--config` 始终优先；两者并存时选 APPDATA 并向 stderr 提示一次。Windows 数据目录改为 `%LOCALAPPDATA%\eas-cli`。
  - 凭据库支持 Windows Credential Manager（`CredWriteW`/`CredReadW`，通用凭据 `TargetName = eas-cli:<email>`，UTF-16 LE blob）；`EAS_PASSWORD` 覆盖逻辑不变。
  - Windows 原生证书库 S/MIME（`src/smime_windows.rs`）：未配置 `pfx_path`/`--pfx` 时走 `CurrentUser\My` 只读身份选择（私钥、有效期、EKU 含 emailProtection 或无 EKU、邮箱匹配，多张取最新 `NotAfter`），支持 `[smime] cert_thumbprint` 消歧；`CryptDecryptMessage` 解密、`CryptVerifyMessageSignature`/`CryptVerifyDetachedMessageSignature` 验签（要求单签名者与 CMS 解码成功，证书链要求 emailProtection EKU 或无 EKU、禁用 AIA 联网与自动根更新、`ca_file` 需含有效自签 CA 根并配合 CMS 内嵌中间证书）、`CryptSignMessage`（SHA-256 opaque，嵌入系统链非根中间证书；链不完整/异常 fail-closed）、`CryptEncryptMessage`（AES-128-CBC）加密；私钥不导出、不落临时文件。配置 `pfx_path` 时仍走 openssl。
  - S/MIME JSON 结果新增可选 `backend` 字段（`openssl_pfx` / `openssl` / `security_cms` / `windows_store`）；Windows 错误/帮助文案平台化。
  - `.github/workflows/ci.yml` 增加 `macos-latest` / `windows-latest` 矩阵（fmt、clippy、test、release build）。
- `skills/eas-cli/` agent 技能文档（`SKILL.md` 与 `commands` / `smime` / `troubleshooting` 参考），覆盖离线检查、账号隔离、附件路径校验、S/MIME 与排障，并已按合并后的行为同步。

### 修复

- S/MIME 内层附件文件名 RFC 2047 解码：解析 `Content-Disposition` 的 `filename`/`filename*` 与 `Content-Type` 的 `name` 时解码 encoded-word（B/Q 编码、相邻 encoded-word 间线性空白按 RFC 2047 忽略、UTF-8/Latin-1）；非法或未知编码保持原值，`--agent` 与 `--open` 使用解码后的文件名（预览扩展名/三校验判定同步生效）；补内层 MIME 单测并验证真实加密邮件中文附件名，`--open` 头栏显示/预览文件命名复验通过。
- Windows 预览与测试兼容（P15，`609d9fa`）：受保护 DACL 校验归一化 `D:PAI`（仍要求 `P`）、临时文件句柄改用 `FILE_READ_ATTRIBUTES`、清理检查补 `SYNCHRONIZE`、相对根句柄重命名改用 `NtSetInformationFile`；detached 验签测试在 Windows 支持注入测试 `pfx_path`。
- 账号与本地状态加固：`--id` 仅当前账号范围解析（共享 DB 仍按账号隔离）；隐藏 Bcc 邮件头输出 `[redacted]`；附件下载增加并发锁、备份/回滚与完整消息身份复查；本地状态变更使用原子事务；修正部分错误提示。
- S/MIME 收信：opaque attached `smime.p7s`（`signed-data` 内嵌 eContent，含 BER 不定长编码）始终以内嵌内容验签并提取正文，不再因服务器提供外部 `body_text` 而跳过 opaque 验签；内嵌正文为空/仅附件时也不再回退展示缓存的外部正文或 `read --html` 的缓存 HTML；解密后的内层载荷（含内层 opaque signedData，即使正文为空/仅附件）同样作为权威正文来源。
- Windows 代码审查修复（三轮及复审补漏）：补齐证书链 emailProtection/无 EKU 语义、自签根 CA 分类、内嵌中间证书、签名失败/链状态校验与自动根更新禁用、CMS 解码失败 fail-closed、多签名者拒绝、错误码细分（含 `CRYPT_E_NO_DECRYPT_CERT`/`CRYPT_E_NO_SIGNER`）、创建时受保护 DACL 与目录继承、既有文件 ACL 收紧拒绝 reparse point、附件目录与显式 `-o`（含相对路径基于当前目录展开）祖先 junction 检查、显式输出路径结尾分隔符、Windows `--pfx-pass-stdin` 所有模式一致校验、终端 Ctrl handler 与清理顺序、运行时测试 RAII 清理及私钥容器残留校验、BER 跨层深度限制与负向测试。

### 验证

- 2026-12-23 macOS（v0.1.2 合并后）：`cargo fmt --all -- --check`、`cargo test --offline --locked`（单元 532 + CLI 12 = 544）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿。
- 2026-12-22 macOS：`cargo fmt --all -- --check`、`cargo test --offline --locked`（单元 498 + CLI 11 = 509）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿。
- 2026-12-22 4090-1win（Windows 11 Pro，Rust 1.98.1 MSVC）：`OPENSSL_CONF=NUL EAS_TEST_WINDOWS_CERT_STORE=1 cargo test --offline --locked`（单元 511 + CLI 12）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --offline --locked --release` 全绿；运行时验证原生 AES-CBC 加密、attached/detached 验签、`ca_file` 链校验（含三级链、错误/无 EKU、自签根 CA 判定、错 CA）、CMS 解码失败 fail-closed、`CurrentUser\My` 只读查找错误路径、受保护 DACL 与目录继承、reparse point 拒绝、相对 `-o` 目录 junction 检查（测试临时合成证书，无证书/私钥入库）。
- 2026-12-22 4090-1win 交互式桌面会话（第二轮整改后）：Credential Manager 往返测试、原生证书库签名/解密往返测试、签名嵌入中间证书及缺中间证书 fail-closed 验证通过；真实联网 `login`/`folders`/`sync`/`list`、明文带附件 `send`→回取/下载/删除，以及 `sign`（`verified`）、`encrypt`（`decrypted`）、`sign --encrypt`（`decrypted_and_verified`）自发自收全部通过，`backend = windows_store`，测试信与临时合成证书已清理（My/CA/Root 无残留测试证书）。
- 第三轮整改后 4090-1win SSH 非交互验证：非交互全量 511+12 通过；`interactive_sign_fails_closed_when_intermediate_is_missing` 在 SSH 会话通过并验证私钥容器清理；两项需写入 `CurrentUser\Root` 的交互测试在 SSH 会话因 Windows 限制 `certutil -addstore Root` 返回 `ERROR_NOT_SUPPORTED`（环境限制，测试证书/私钥已由清理守卫移除）。
- 第四轮复审修复清理守卫提前返回问题后，4090-1win 重新同步并复跑全量非交互测试（511+12）、clippy、release build 与 `interactive_sign_fails_closed_when_intermediate_is_missing`（验证正常清理路径执行私钥容器残留检查）；第五轮 Codex 复审无 blocker/should-fix/nit。
- 交互式桌面会话复验（2026-12-22，session 2）：全量单元 511 + CLI 12 通过、`EXIT_CODE=0`；Credential Manager、`interactive_sign_embeds_intermediate_certificate_when_enabled`、`interactive_sign_fails_closed_when_intermediate_is_missing`、`interactive_store_identity_sign_decrypt_roundtrip_when_enabled` 均通过；清理守卫验证私钥容器无残留，My/CA/Root 无测试证书、临时目录无残留。
- Windows CI workflow 已添加，按约定未 push，尚未在远端实际运行。

## [0.1.1] - 2026-12-22

### 新增

- `watch`：Ping 长轮询监听邮件文件夹，有变化时自动对变化文件夹执行增量 `sync`；支持 `-f`（可重复）、`--all`、`--heartbeat`（60..=8000 秒，默认 60）、`--once`、`--json`（NDJSON：`started` / `sync` / `no_changes`）。
- HTML 读信：`read` 在纯文本缺失/为空时自动 Fetch HTML（`BodyPreference Type=2`）并转成可读文本缓存；`read --html` 查看原始 HTML；schema v1→v2 自动迁移新增 `body_html`/`html_state`；`read --json` 增加 HTML 相关字段（`list/search --json` 不输出 `body_html`）。

## [0.1.0] - 2026-12-22

首个版本：macOS 命令行邮件客户端，通过 EAS 12.0（Exchange ActiveSync）访问邮箱。

### 新增

- 账号与凭据：`login` 验证凭据并把密码存入 macOS Keychain（service `eas-cli`）；`whoami` 查看当前账号/服务器/device_id；`version` 与 `--version` 查看版本号（`version --json` 输出结构化结果）。
- 同步与查看：`folders`、`sync`（增量同步、`--all`、进度/耗时、`--quiet`、`--json`）、`list`、`search`、`read`（正文不全时自动 ItemOperations Fetch）、`show`（按序号查看 id/server_id 等元信息，不输出正文、不联网）。
- 顺序序号定位：`list`/`read`/`show` 及 `attachments`/`download`/`mark`/`move`/`delete`/`smime show` 默认按文件夹内由新到旧的顺序序号（1 = 最新）定位；`-f/--folder` 指定文件夹；`--id` 兼容按本地 message id / ServerId 唯一前缀定位；`list --reverse` 反向展示但序号不变，`list --id` 额外显示本地 id；`read`/`show` 支持 `--latest`（配 `--reverse` 取最旧）。
- 附件：`attachments` 列出附件元信息；`download` 安全文件名、重名去重、原子写入。
- 发信：`send` 发送 raw MIME（纯文本/HTML、附件、中文主题、`--dry-run`、`--no-save-sent`）。
- 邮件状态变更：`mark`（已读/未读）、`move`、`delete`（默认移入已删除，`--permanent` 永久删除）。
- S/MIME 收信：自动检测 `smime.p7m`/`smime.p7s`，`read`/`smime show` 解密/验签并展示正文与签名者摘要（支持系统钥匙串身份或 `[smime]` 配置的 pfx）。
- S/MIME 发信：`certs` 查询/缓存收件人证书（GAL ResolveRecipients），`send --sign`/`--encrypt`/`--sign --encrypt` 生成 CMS 签名/加密邮件；缺任一收件人有效证书时报错不发送。
- 全局选项：`--config PATH`、`--json`、`-q/--quiet`；统一退出码与脱敏错误输出。
- 工程：离线测试（单元测试 + `tests/cli.rs` 端到端测试）、WBXML 编解码纯函数、release 构建说明。

### 修复

- S/MIME 解密内层签名 warning 去重，避免重复拼接无 `ca_file` 时的验签提示。
