# Changelog

本项目的所有重要变更都记录在此文件中。

格式参考 [Keep a Changelog](https://keepachangelog.com/zh-CN/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/lang/zh-CN/)。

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
