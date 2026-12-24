# S/MIME 参考（收信解密/验签、发信签名/加密、证书）

> 平台支持：官方完整支持 macOS / Windows。Linux 仅有限路径可用：设置 `EAS_PASSWORD`，并显式配置
> `[smime] pfx_path` 走 OpenSSL；Linux 没有可用的系统凭据库，未配置 pfx 时也不能使用 macOS 登录
> 钥匙串 / `security cms`。

## 配置

`config.toml` 可选 `[smime]` 段（整段缺失时用默认值；路径不展开 `~`）。默认配置路径：
macOS/Linux（Linux 仅有限支持）`~/.config/eas-cli/config.toml`；Windows `%APPDATA%\eas-cli\config.toml`（兼容
`%USERPROFILE%\.config\eas-cli\config.toml`）；`--config PATH` 始终优先。

```toml
[smime]
pfx_path = "/path/to/identity.pfx"              # PKCS#12 身份；设置后优先走 openssl（跨平台，非交互）
pfx_password_env = "EAS_PFX_PASSWORD"           # p12 密码所在环境变量名（默认 EAS_PFX_PASSWORD）
ca_file = "/path/to/chain.pem"                  # 可选；验签校验证书链；未设则未校验证书链并给 warning
default_mode = "plain"                          # plain | sign | encrypt | sign_encrypt
cert_thumbprint = "AA:BB:CC:..."                # 可选；Windows 原生证书库多张匹配时指定 SHA-1 指纹
```

- pfx 密码只经环境变量（子进程 env + `openssl -passin env:VAR`）或 stdin 传给子进程，不进入
  argv、配置文件、数据库或日志。不要在命令行内联设置 `EAS_PFX_PASSWORD`（或 `[smime]
  pfx_password_env` 指定的变量）为值（会覆盖已有环境变量并写入 shell 历史）；预先在环境中设置
  或走 stdin。
- `pfx_path` 已配置但对应环境变量未设置/为空时返回明确配置错误（**不静默回退系统证书库**）；
  错误提示会提示可 unset `pfx_path`：非 Windows（含 Linux）的提示文案为
  `use the macOS keychain (security cms)`（实际仅 macOS 可用；Linux 未配置 pfx 时仍会尝试执行
  `security cms` 并失败，必须配置 pfx），Windows 为 `use the Windows certificate store`。
- `cert_thumbprint` 仅用于 Windows 原生证书库 `CurrentUser\My` 身份消歧：接受大小写与冒号/空格/
  连字符分隔的 40 位十六进制 SHA-1 指纹；配置后只按该指纹定位，仍要求证书满足可用性条件。
- 临时文件：Unix 临时目录权限 0700、文件 0600；Windows 没有 POSIX mode，依赖当前用户 ACL
  （默认位于 `%TEMP%` 等用户目录）；成功/失败后自动清理。

## 收信：解密与验签

### 检测

消息满足任一条件即视为 S/MIME（加密优先于签名）：
- 附件 `display_name` 或 `file_reference` 的 basename 为 `smime.p7m` / 以 `.p7m` 结尾 → `encrypted`；
- basename 为 `smime.p7s` / 以 `.p7s` 结尾 → `signed`；
- 消息 `smime` 字段（同步时写入）为 `encrypted` / `signed`（或其别名）。

`read` 检测到 S/MIME 时自动走解密/验签管线；也可显式用：

```bash
eas-cli read 1 --json
eas-cli smime show 1
eas-cli smime show 1 --json
eas-cli smime show --id 62 --json
```

`smime show` 位置参数默认 seq（同其它邮件命令）；`--id` 在当前账号范围内解析本地 message id /
ServerId 唯一前缀（忽略 `-f`，其他账号消息视为未找到）。`smime show` 对非 S/MIME 消息直接报
`invalid input: message ... is not an S/MIME message`（退出 1）。

### 取 S/MIME 附件字节

1. 附件 `local_path` 存在且可读 → 直接读本地（不解析凭据、不联网）；
2. 否则解析凭据并通过 ItemOperations Fetch 取回（幂等；只在内存/临时文件处理，**不落持久
   attachments 目录**，不修改 `attachment.local_path`）。

处理顺序：`read`/`smime show` 先按该命令模式执行正文/HTML 阶段（Fetch 条件见 `commands.md`
的 `read` 章节；默认模式下纯文本为空但 HTML 已完整缓存时可本地转换，不联网、不取凭据）。正文/HTML
阶段的 Fetch 失败（网络、协议/解析，以及 Fetch 期间 HTTP 401/403）按读信规则降级为 warning +
退出 0，不会中止命令；凭据解析阶段的 Auth 失败在本地有可展示内容（含本地可读 S/MIME 附件）时
也是 warning + 退出 0，本地无内容时命令直接失败（退出 3），**不会进入 S/MIME 附件降级**。
只有正文阶段通过后，S/MIME 附件的凭据解析失败、Fetch 失败（含 Fetch 期间 HTTP 401/403）或身份
复查错误才降级为 `smime.status=unverified` 并带 `smime.error`，命令仍退出 0。两步与正文 Fetch
相互独立：即使 `body_state=full` 且 `html_state=full`，只要 S/MIME 附件没有可读的本地
`local_path`，仍可能解析凭据并尝试 Fetch 附件（需要联网）。严格离线请确认正文/HTML 与 S/MIME
附件的本地缓存都可用，或改用 `show`/`list`/`search`/`attachments`。

本地读取、Fetch 前后会按完整消息/附件身份复查；消息或附件被删除、替换或 id 被复用时，错误提示
`message <id> no longer exists or has changed locally; run \`eas-cli sync\` and retry` 或
`attachment <id> in message <mid> no longer exists or has changed locally; run \`eas-cli sync\` and retry`。
`read`/`smime show` 在正文阶段通过后才进入 S/MIME 附件处理，此时这类身份复查错误会被捕获为
`SmimeResult::error_result`：`smime.status=unverified`、`smime.error=configuration error: ...`，
human 显示 `S/MIME error: configuration error: ...`，命令仍退出 0；目标解析/正文阶段的身份错误则是
顶层 `configuration error`、退出 1。

### 加密邮件（`smime.p7m`）

- 配置了 `[smime] pfx_path`：跨平台优先用 `openssl pkcs12` 提取临时 key/cert（默认
  失败自动回退 `-legacy`）+ `openssl cms -decrypt`。
- 未配置 `pfx_path`：
  - macOS 未配置 `pfx_path` 时走 `security cms -D -i <file>`：使用登录钥匙串里的 S/MIME 身份，
    **首次/钥匙串锁定时可能弹授权框**（无人值守或锁屏会等待，超时 90s）。Linux 没有该命令，
    必须显式配置 `pfx_path` + OpenSSL（当前源码在 Linux 未配置 pfx 时仍会尝试执行 `security cms`
    并失败，不能使用）。
  - Windows：用原生证书库 `CurrentUser\My`（CryptoAPI，私钥不导出、不落临时文件；可能触发
    智能卡/PIN 系统提示）。身份要求有私钥、当前有效、EKU 含 `emailProtection`（或无 EKU）、
    证书邮箱与当前账号匹配；多张有效时取 `NotAfter` 最新，仍不唯一时用 `[smime]
    cert_thumbprint` 指定。
- 解密出的内容若为内层 PKCS#7 signedData 或 `multipart/signed`，继续拆包验签：
  - Windows 未配置 `pfx_path` 时走原生证书库验签；
  - 配置了 `pfx_path`，或非 Windows 环境（macOS/Linux）未配置 `pfx_path` 时用 `openssl cms -verify`；
  - 配置了 `ca_file`：校验证书链；
  - 未配置 `ca_file`：未校验证书链时给 warning
    `certificate chain was not verified (no [smime] ca_file configured)`；
  - 证书链校验失败时会用 `-noverify` 再试一次以展示正文，并 warning
    `signed content extracted with -noverify; certificate chain verification failed`。
- MIME 正文（text/plain 优先，其次 text/html）解 base64/quoted-printable/charset 后作为
  `body_text` 展示。
- **内层 MIME（P15 `InnerMime`）**：成功解密的内层载荷与 opaque signedData 的 eContent 会解析为
  `InnerMime`（html/text/inline_parts/attachments），解析结果**仅内存持有**，不落临时文件、不写 DB；
  限制 `MAX_MIME_DEPTH=16`、`MAX_MIME_PARTS=1000`、`MAX_MIME_TOTAL_BYTES=64 MiB`，超限/解析失败
  给 warning 并按可用内容降级。默认 human、`--agent`、`--open` 使用内层 HTML/纯文本、CID 内嵌图与
  内层附件；旧 `--html`/`--json`/`--html --json` 仍只使用旧的 `body_text`/`smime` 投影，语义不变。
  内层附件在 `--agent` 中为 `source:"smime_inner"`、`id:null`、`index` 0-based；`--open` 对
  三校验（MIME/扩展名/魔数一致）通过的 raster 图片写 `attachment-<n>.<ext>`，其余写
  `attachment-<n>.bin` 且不生成链接；`download` 不寻址内层附件。内层附件 `filename`/`name`
  中的 RFC 2047 encoded-word（B/Q，含相邻 encoded-word）会解码为可读文件名，非法/未知编码保留
  原值；预览的扩展名与三校验判定使用解码后的文件名。

### 签名邮件（`smime.p7s`）

- 从 p7s 提取签名者摘要（`subject` / `issuer` / `email`）。
- **opaque signedData（内嵌 eContent）**：识别后以 eContent 解析出的 MIME 正文为权威（text/plain
  优先，其次 text/html）；eContent 为空或仅附件时正文为空，不回退缓存 `Body`/HTML，也不对缓存
  `Body` 做 detached 验签。验签后端与 `ca_file`/链校验失败回退正文规则同加密内层 signedData。
  eContent MIME 解析失败时给 warning `failed to parse signed MIME content: ...`，与验签 warning
  以 `; ` 合并。
- **detached（无 eContent）**：用缓存 `Body` 的原样/换行归一化（LF/CRLF）候选验签；EAS 同步下来的
  `Body` 是服务器提取后的文本，不是原始签名 MIME 实体，通常返回 `verification_failed`（不会冒充
  valid）并仍展示缓存正文；`Body` 缺失时为 `unverified`（warning 说明没有可验原文）。

### 结果与输出

- **解密明文与 opaque signedData 的 eContent 正文不会写回 DB**（不改 `message.body_text` /
  `body_state` / `local_path`）。
- 权威正文（opaque signedData 或成功解密的内层载荷）展示时不回退消息缓存正文/HTML：`read`
  （含 `--html`）与 `smime show` 的 human 正文只显示 `smime.body_text`（空则 `(empty body)`）；
  P15 模式（默认 human/`--agent`/`--open`）以 `InnerMime` 为权威来源（HTML/纯文本/CID/内层附件）；
  旧 `--html`/`--json`/`--html --json` 的展示与 JSON 字段保持旧语义（均不回落外层缓存正文/HTML）；
  JSON 顶层 message 字段仍为本地缓存值，内部标记 `body_authoritative` 不输出到 JSON。
- `--agent` 的 `smime` 是独立投影 `{kind,status,backend,signer,warning,error}`（不含 `body_text`，
  正文统一在 `body.blocks`）；旧 `--json` 的 `smime` 对象结构（含 `body_text` 等）不变。
- 正文阶段通过后的 S/MIME 处理失败不崩溃：`read`/`smime show` 仍输出状态与脱敏错误，退出码 0
  （消息本身找不到/不是 S/MIME/正文阶段直接错误如凭据解析 Auth 失败且本地无可展示内容等前置错误除外；
  正文/HTML Fetch 失败本身按 warning 降级、退出 0）。
- human 输出增加一行：`S/MIME: <encrypted|signed>; <status>; signer: <subject 或 email>`
  状态文案：`decrypted; signature valid`（decrypted_and_verified）、`decrypted`、`signature valid`、
  `signature verification failed`、`unverified`；有 warning/error 时下一行
  `S/MIME warning: ...` / `S/MIME error: ...`。
- 降级提示 `Note: S/MIME ... message`（来自 `smime_hint`）**只在 `read`** 显示：`read` 在降级
  （有 error 或 status 为 `verification_failed`/`unverified`）时追加该行；`smime show` 传入 hint
  为 `None`，**不显示**该 `Note:` 行（即使降级，也只显示 `S/MIME:` 状态与 warning/error）。
- `read --json` 顶层 `smime` 字段为对象（无 S/MIME 结果时为消息原值）：
  ```json
  {
    "kind": "encrypted",
    "status": "decrypted_and_verified",
    "backend": "openssl_pfx",
    "signer": {"subject": "...", "issuer": "...", "email": "..."},
    "body_text": "...",
    "warning": "...",
    "error": "..."
  }
  ```
  除 `kind`/`status` 外字段按需省略。`backend` 可选，值为 `openssl_pfx`（pfx + openssl）、
  `openssl`（openssl 验签）、`security_cms`（macOS `security cms` 解密）或 `windows_store`
  （Windows 原生证书库）。`smime_hint` 顶层字段为 `S/MIME encrypted message` /
  `S/MIME signed message` / `S/MIME message` 或 `null`。
- `smime show --json`：
  `{message:{id, server_id, subject, from_addr, received_at, body_state}, smime:{...},
  fetched, fetch_warning}`。

## 发信：签名与加密

### 模式

- `--sign`：仅签名，外层 `application/pkcs7-mime; smime-type=signed-data`（文件名 `smime.p7s`），
  opaque signedData；需要签名身份：非 Windows（macOS/Linux，Linux 仅有限支持）需要 pfx，
  Windows 未配置 pfx 时可用 `CurrentUser\My` 原生证书库身份。
- `--encrypt`：仅加密，外层 `smime-type=enveloped-data`（文件名 `smime.p7m`），AES-128-CBC；
  不需要 pfx（自身证书可来自 GAL/缓存，或配置的 pfx signer cert 兜底；Windows 未配置 pfx 时
  也可取当前用户证书库身份兜底）。
- `--sign --encrypt`：先签名后加密（signedData 作为加密内容）；加密收件人证书先查，再签名。
- 两者都不给：用 `[smime] default_mode`（`plain` 默认，不签名不加密）；给了 flag 就以 flag 为准。
- 外层头仍写 `Bcc` 供服务器路由；S/MIME 内层 MIME（签名/加密的内容）**不写 Bcc 头**，避免向
  收件人暴露密送地址。

### pfx 与密码

- pfx 路径：`--pfx PATH`（可用于 `send` / `reply` / `draft send`）覆盖 `[smime] pfx_path`。非 Windows（macOS/Linux，
  Linux 仅有限支持）签名必须能定位 pfx；Windows 未配置 pfx 且未传 `--pfx` 时签名使用原生证书库
  身份（多张匹配可用 `[smime] cert_thumbprint` 指定）。
- 密码来源：`--pfx-password-stdin`（从 stdin 读一行，不能为空；不能与 `--body-file -`
  同用，冲突时 `invalid input` 退出 1，不是 clap 退出 2）优先；否则读 `[smime] pfx_password_env` 指定的环境变量（默认
  `EAS_PFX_PASSWORD`）。环境变量未设置/为空时报配置错误（不静默回退系统证书库）。
- `--dry-run` 不读 pfx/证书，只构造外层 MIME 预览（空 payload）并输出 `Mode:` 与头摘要。
- Windows 未配置 pfx 时签名使用 `CryptSignMessage`（SHA-256、opaque attached）、加密使用
  `CryptEncryptMessage`（AES-128-CBC），私钥只通过系统证书库/CNG 使用不导出；收件人证书元数据
  解析（`certs`、`send --encrypt` 的 GAL/缓存校验）仍经 `openssl x509`（需要 openssl）。

### 加密收件人证书

- 收件人集合 = `To + Cc + Bcc + 自己（From）`，归一化去重（trim+小写）。
- 流程：本地 `cert_cache`（逐张校验）→ 缺失地址合并为一次 GAL `ResolveRecipients`（每个地址独立
  `<To>`，`CertificateRetrieval=1`）→ 合格证书写入 `cert_cache`（source `gal`）→ 自身邮箱仍缺且
  配置了 `[smime] pfx_path` 时用 pfx signer 证书兜底（source `pfx`，不写缓存）；Windows 未配置
  pfx 时也可用当前用户证书库身份兜底（source `windows_store`，不写缓存）→ 仍有缺失则**报错
  不发送、不降级明文**（退出码 1）。
- 缺失/校验错误信息：缺失地址与原因会列出；隐藏 Bcc 地址（不在 To/Cc/From 中可见的 Bcc）会以
  `[redacted]` 替换，包括可见收件人原因文本和 GAL 直接错误；隐藏 Bcc 的标签为
  `bcc recipient: <reason>`。可见收件人的地址/原因仍可能正常显示；成功输出、`--dry-run`、MIME
  摘要和 JSON 只显示 Bcc 数量。
- 证书校验规则：有效期 `not_before <= now < not_after`；EKU 含 `emailProtection`；KeyUsage 至少
  含 `Key Encipherment` / `Key Agreement` / `Data Encipherment` 之一；证书内 email（subject
  emailAddress 或 SAN rfc822Name）与地址大小写不敏感一致。多张有效证书取 `not_after` 最晚（并列
  取 `not_before` 较晚，再按 SHA-256 指纹字典序稳定选择）。
- 证书元数据通过 `openssl x509` 子进程解析（DER 先转 PEM，再以 `-inform PEM` 经 stdin 传入，不落
  临时文件；Windows 也需要）。

### 常用命令

```bash
eas-cli certs bob@example.com --json
eas-cli certs alice@example.com bob@example.com --refresh

# 发信前先 dry-run 核对模式与外层头（不联网、不读 pfx/证书，不需要 pfx 密码）
eas-cli send --to bob@example.com --subject "签名" --body "hi" --sign --dry-run

# 需 pfx 的模式：预先在环境中设置 EAS_PFX_PASSWORD（或 [smime] pfx_password_env 指定的变量）后运行
eas-cli send --to bob@example.com --subject "签名" --body "hi" --sign
eas-cli send --to bob@example.com --subject "加密" --body "hi" --encrypt
eas-cli send --to bob@example.com --subject "密文" --body "hi" --sign --encrypt

# 或从 stdin 提供 pfx 密码（读第一行；不能与 --body-file - 同用）
eas-cli send --to bob@example.com --subject "hi" --body "x" --sign --pfx /path/id.pfx --pfx-password-stdin
```

- 不要在命令行内联设置 `EAS_PFX_PASSWORD` 为值（会覆盖已有环境变量并写入 shell 历史）；预先在
  环境中设置或走 stdin。`--dry-run` 不需要 pfx 密码/环境变量；`--encrypt` 通常不需要 pfx（自身
  证书可来自缓存/GAL 或 pfx signer cert / Windows 证书库兜底）。
- Windows 未配置 pfx 的原生签名/加密不需要 openssl；但收件人证书元数据解析仍需 `openssl x509`。

### `certs` 细节

- 默认缓存优先：缓存中通过校验的证书直接返回（按上述规则选一张），并**保留原 `cert_cache.source`**
  （可能是 `manual`、`signed_mail` 等缓存来源；缺少 source 时按 `gal` 处理）；缓存损坏/过期/不匹配
  的记录原因，并继续查 GAL；`--refresh` 忽略缓存强制查 GAL 并更新缓存（写入 source `gal`）。
- 每个请求地址都输出一项：成功含 `subject`, `issuer`, `not_before`, `not_after`, `fingerprint`
  （SHA-256，openssl 风格大写冒号十六进制）, `source`；缺失含 `error`（原因）。`source` 可能是
  缓存原值、新查 GAL 的 `gal`、自身 pfx 兜底的 `pfx`，或 Windows 未配置 pfx 时当前用户证书库兜底的
  `windows_store`。
- 有缺失时：先打印全部结果（JSON 也是完整数组），再以退出码 1 报错到 stderr
  （`no usable S/MIME certificate for: <email> (<reason>); ...`）。
- 该命令仍会解析凭据并构造 Transport（即使缓存全命中、不会实际发请求）。

## 安全注意

- 不自行打开/导出 `.pfx`/`.p12`/私钥文件；不打印 pfx 密码；不把解密明文写进日志、提交或共享位置。
- 不要在命令行内联设置 `EAS_PFX_PASSWORD`（或 `[smime] pfx_password_env` 指定的变量）为值（会
  覆盖已有环境变量并写入 shell 历史）；预先在环境中设置或用 `--pfx-password-stdin`。
- `send` 证书查找/校验相关错误中的隐藏 Bcc 地址会替换为 `[redacted]`；可见收件人地址/原因仍可能
  出现在错误输出中，向用户汇报时按需最小化地址，不要把原始 stderr 无谓地扩散到共享位置。
- 解密/验签依赖外部命令或系统库：`openssl`（超时 30s）、macOS `security`（超时 90s）、Windows
  原生证书库/CryptoAPI；错误诊断摘要脱敏并截断。Windows 原生解密/验签/签名不依赖 openssl，但
  证书元数据解析（`certs`、加密收件人校验、pfx/证书库证书信息）仍经 `openssl x509`。
- 账号密码与 S/MIME 后端不要混淆：`login` 在 macOS 通过原生 Security framework 通用密码项
  （service `eas-cli`，account 邮箱）读写密码，不经过外部 `security` CLI 或命令行参数，支持长 UTF-8、
  换行与更新语义；Windows 使用 Credential Manager 通用凭据（TargetName `eas-cli:<email>`）。
  Linux/其他非 Windows 非 macOS 没有可用系统凭据库（读取固定失败、写入报仅 macOS 可用），需用
  `EAS_PASSWORD`。macOS 未配置 pfx 时 `security cms` 只是 S/MIME 收信读取钥匙串身份的路径。
  `EAS_PASSWORD` 仍可临时覆盖凭据库密码。不要自行在命令行拼接密码。
