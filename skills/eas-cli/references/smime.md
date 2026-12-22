# S/MIME 参考（收信解密/验签、发信签名/加密、证书）

## 配置

`config.toml` 可选 `[smime]` 段（整段缺失时用默认值；路径不展开 `~`）：

```toml
[smime]
pfx_path = "/path/to/identity.pfx"              # PKCS#12 身份；设置后优先走 openssl（非交互）
pfx_password_env = "EAS_PFX_PASSWORD"        # p12 密码所在环境变量名（默认 EAS_PFX_PASSWORD）
ca_file = "/path/to/chain.pem"                  # 可选；验签校验证书链；未设则 -noverify
default_mode = "plain"                          # plain | sign | encrypt | sign_encrypt
```

- pfx 密码只经环境变量（子进程 env + `openssl -passin env:VAR`）或 stdin 传给子进程，不进入
  argv、配置文件、数据库或日志。不要在命令行内联设置 `EAS_PFX_PASSWORD`（或 `[smime]
  pfx_pass_env` 指定的变量）为值（会覆盖已有环境变量并写入 shell 历史）；预先在环境中设置或走
  stdin。
- `pfx_path` 已配置但对应环境变量未设置/为空时返回明确配置错误（**不静默回退钥匙串**）。
- 临时目录 0700 / 文件 0600，成功失败后自动清理。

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

`smime show` 位置参数默认 seq（同其它邮件命令，`--id`/`-f` 规则相同）；非 S/MIME 消息直接报
`invalid input: message ... is not an S/MIME message`（退出 1）。

### 取 S/MIME 附件字节

1. 附件 `local_path` 存在且可读 → 直接读本地（不解析凭据、不联网）；
2. 否则解析凭据并通过 ItemOperations Fetch 取回（幂等；只在内存/0600 临时文件处理，**不落持久
   attachments 目录**，不修改 `attachment.local_path`）。

这两步与正文/HTML Fetch **相互独立**：即使 `body_state=full` 且 `html_state=full`，只要 S/MIME 附件
没有可读的本地 `local_path`，`read`/`smime show` 仍会解析凭据并尝试 Fetch 附件（需要联网）。凭据
解析失败或 Fetch 失败时结果降级为 `status=unverified` + `error`，命令仍退出 0。严格离线请确认该
附件 `local_path` 可读，或改用 `show`/`list`/`search`/`attachments`。

`smime show` 会先按读信逻辑补全正文（需要时 Fetch），再处理 S/MIME；`read` 同样先完成正文 Fetch。

### 加密邮件（`smime.p7m`）

- 配置了 `pfx_path`：用 `openssl pkcs12` 提取临时 key/cert（默认失败自动回退 `-legacy`）+ `openssl
  cms -decrypt`。
- 未配置 `pfx_path`：用 macOS `security cms -D -i <file>`（登录钥匙串里的 S/MIME 身份）。
  **首次/钥匙串锁定时可能弹授权框**，无人值守或锁屏会等待（超时 90s）；自动化场景建议配置
  `pfx_path` + 环境变量密码。
- 解密出的内容若为内层 PKCS#7 signedData 或 `multipart/signed`，继续拆包并用 `openssl cms
  -verify` 验签：
  - 配置了 `ca_file`：校验证书链；
  - 未配置 `ca_file`：使用 `-noverify`，warning 为
    `certificate chain was not verified (no [smime] ca_file configured)`；
  - 证书链校验失败时会用 `-noverify` 再试一次以展示正文，并 warning
    `signed content extracted with -noverify; certificate chain verification failed`。
- MIME 正文（text/plain 优先，其次 text/html）解 base64/quoted-printable/charset 后作为
  `body_text` 展示。

### 签名邮件（`smime.p7s`）

- 从 p7s 提取签名者摘要（`subject` / `issuer` / `email`）。
- EAS 同步下来的 `Body` 是服务器提取后的文本，不是原始签名 MIME 实体；detached 验签通常返回
  `verification_failed`（不会冒充 valid）。若 `Body` 缺失则为 `unverified`。

### 结果与输出

- **解密明文不会写回 DB**（不改 `message.body_text` / `body_state` / `local_path`）。
- 处理失败不崩溃：`read`/`smime show` 仍输出状态与脱敏错误，退出码 0（除非消息本身找不到/不是
  S/MIME 等前置错误）。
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
    "signer": {"subject": "...", "issuer": "...", "email": "..."},
    "body_text": "...",
    "warning": "...",
    "error": "..."
  }
  ```
  除 `kind`/`status` 外字段按需省略。`smime_hint` 顶层字段为
  `S/MIME encrypted message` / `S/MIME signed message` / `S/MIME message` 或 `null`。
- `smime show --json`：
  `{message:{id, server_id, subject, from_addr, received_at, body_state}, smime:{...},
  fetched, fetch_warning}`。

## 发信：签名与加密

### 模式

- `--sign`：仅签名，外层 `application/pkcs7-mime; smime-type=signed-data`（文件名 `smime.p7s`），
  opaque signedData；需要 pfx 身份。
- `--encrypt`：仅加密，外层 `smime-type=enveloped-data`（文件名 `smime.p7m`），AES-128-CBC；
  不需要 pfx（自身证书可来自 GAL/缓存，或配置的 pfx signer cert 兜底）。
- `--sign --encrypt`：先签名后加密（signedData 作为加密内容）；加密收件人证书先查，再签名。
- 两者都不给：用 `[smime] default_mode`（`plain` 默认，不签名不加密）；给了 flag 就以 flag 为准。
- 外层头仍写 `Bcc` 供服务器路由；S/MIME 内层 MIME（签名/加密的内容）**不写 Bcc 头**，避免向
  收件人暴露密送地址。

### pfx 与密码

- pfx 路径：`--pfx PATH` 覆盖 `[smime] pfx_path`。签名必须能定位 pfx，否则报配置错误。
- 密码来源：`--pfx-password-stdin`（从 stdin 读一行，不能为空；不能与 `--body-file -`
  同用）优先；否则读 `[smime] pfx_password_env` 指定的环境变量（默认
  `EAS_PFX_PASSWORD`）。环境变量未设置/为空时报配置错误（不静默回退钥匙串）。
- `--dry-run` 不读 pfx/证书，只构造外层 MIME 预览（空 payload）并输出 `Mode:` 与头摘要。

### 加密收件人证书

- 收件人集合 = `To + Cc + Bcc + 自己（From）`，归一化去重（trim+小写）。
- 流程：本地 `cert_cache`（逐张校验）→ 缺失地址合并为一次 GAL `ResolveRecipients`（每个地址独立
  `<To>`，`CertificateRetrieval=1`）→ 合格证书写入 `cert_cache`（source `gal`）→ 自身邮箱仍缺且
  配置了 `[smime] pfx_path` 时用 pfx signer 证书兜底（source `pfx`，不写缓存）→ 仍有缺失则**报错
  不发送、不降级明文**（退出码 1）。错误信息列出缺失地址与原因。若缺失的是 Bcc 地址且不在可见
  收件人中，外层标签显示 `bcc recipient: <reason>` 而不是地址前缀；**但 `<reason>` 可能包含完整
  地址**（例如证书校验失败原因 `certificate email addresses [...] do not match <target>`，或 GAL
  失败详情），所以失败时 stderr 仍可能泄露 Bcc/收件人地址。不要把失败命令的原始 stderr 直接转发
  或贴到共享位置；先脱敏，向用户汇报时避免复述 Bcc 地址。
- 证书校验规则：有效期 `not_before <= now < not_after`；EKU 含 `emailProtection`；KeyUsage 至少
  含 `Key Encipherment` / `Key Agreement` / `Data Encipherment` 之一；证书内 email（subject
  emailAddress 或 SAN rfc822Name）与地址大小写不敏感一致。多张有效证书取 `not_after` 最晚（并列
  取 `not_before` 较晚，再按 SHA-256 指纹字典序稳定选择）。
- 证书元数据通过 `openssl x509` 子进程解析（DER 走 stdin，不落临时文件）。

### 常用命令

```bash
eas-cli certs bob@example.com --json
eas-cli certs alice@example.com bob@example.com --refresh

# 发信前先 dry-run 核对模式与外层头（不联网、不读 pfx/证书，不需要 pfx 密码）
eas-cli send --to bob@example.com --subject "签名" --body "hi" --sign --dry-run

# 需 pfx 的模式：预先在环境中设置 EAS_PFX_PASSWORD（或 [smime] pfx_pass_env 指定的变量）后运行
eas-cli send --to bob@example.com --subject "签名" --body "hi" --sign
eas-cli send --to bob@example.com --subject "加密" --body "hi" --encrypt
eas-cli send --to bob@example.com --subject "密文" --body "hi" --sign --encrypt

# 或从 stdin 提供 pfx 密码（读第一行；不能与 --body-file - 同用）
eas-cli send --to bob@example.com --subject "hi" --body "x" --sign --pfx /path/id.pfx --pfx-password-stdin
```

- 不要在命令行内联设置 `EAS_PFX_PASSWORD` 为值（会覆盖已有环境变量并写入 shell 历史）；预先在
  环境中设置或走 stdin。`--dry-run` 不需要 pfx 密码/环境变量；`--encrypt` 通常不需要 pfx（自身
  证书可来自缓存/GAL 或 pfx signer cert 兜底）。
- 失败命令的 stderr 可能含收件人/Bcc 地址，转发前先脱敏。

### `certs` 细节

- 默认缓存优先：缓存中通过校验的证书直接返回（按上述规则选一张）；缓存损坏/过期/不匹配的记录
  原因，并继续查 GAL；`--refresh` 忽略缓存强制查 GAL 并更新缓存。
- 每个请求地址都输出一项：成功含 `subject`, `issuer`, `not_before`, `not_after`, `fingerprint`
  （SHA-256，openssl 风格大写冒号十六进制）, `source`（`gal`/`pfx`）；缺失含 `error`（原因）。
- 有缺失时：先打印全部结果（JSON 也是完整数组），再以退出码 1 报错到 stderr
  （`no usable S/MIME certificate for: <email> (<reason>); ...`）。
- 该命令仍会解析凭据并构造 Transport（即使缓存全命中、不会实际发请求）。

## 安全注意

- 不自行打开/导出 `.pfx`/`.p12`/私钥文件；不打印 pfx 密码；不把解密明文写进日志、提交或共享位置。
- 不要在命令行内联设置 `EAS_PFX_PASSWORD`（或 `[smime] pfx_pass_env` 指定的变量）为值（会覆盖已有
  环境变量并写入 shell 历史）；预先在环境中设置或用 `--pfx-pass-stdin`。
- 失败命令的原始 stderr（尤其 `send` 的收件人证书查找/校验失败）可能包含 Bcc/收件人地址；不要
  直接转发或贴到共享位置，先脱敏。
- 解密/验签依赖外部命令：`openssl`（超时 30s）与 `security`（超时 90s）；错误诊断摘要脱敏并截断。
- 账号密码经 `login` 写入 Keychain 时由实现调用系统 `security`，密码会作为该子进程参数短暂出现
  （当前实现限制）；用户输入仍应走 stdin/交互/Keychain，不要自行在命令行拼接密码。
