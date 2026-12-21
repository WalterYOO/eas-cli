# EAS 协议笔记

协议实测发现与实现约定（按阶段补充）。

## P2 实测（2026-12-22）

- **TLS**：`mail.example.com:443` 证书链可被 `ureq 2` 默认 `webpki-roots` 验证（`login` FolderSync 与 `folders` 实测通过）；暂时不需要 `native-certs` / 系统信任库。
- **OPTIONS**：HTTP `OPTIONS https://{server}/Microsoft-Server-ActiveSync`，不带 Authorization/body；响应头 `MS-ASProtocolVersions` / `MS-ASProtocolCommands` 以逗号分隔。
- **业务请求**：`POST` 同 URL，query 顺序 `Cmd/User/DeviceId/DeviceType`（`@` 编码 `%40`）；headers `Authorization: Basic`、`Content-Type: application/vnd.ms-sync.wbxml`、`MS-ASProtocolVersion: 12.0`。ureq 禁用自动重定向（3xx 视为协议错误，避免 POST 变 GET）。
- **FolderSync(SyncKey=0)** 返回 7 个文件夹：`1` 收件箱(type 2)、`2` 草稿箱(3)、`3` 已发送(5)、`4` 已删除(4)、`5` 垃圾邮件(12)、`Contact:DEFAULT` CONTACTS(9)、`Event:DEFAULT` CALENDAR(8)。
- **配置/凭据**：默认 `~/.config/eas-cli/config.toml`（0600、原子替换）；Keychain 通用密码项 service=`eas-cli`、account=`{email}`；`EAS_PASSWORD` 优先于 Keychain。
- **交互输入**：`stty -echo` + DropGuard/self-pipe 信号处理，确保 SIGINT/SIGTERM/panic 后恢复终端回显（退出码 130/143）。

## P3 实测（2026-12-22）

- **Sync 请求**：`SyncKEY=0` 先 bootstrap（返回 `SyncKey` 如 `1`），随后带 `SyncKey`、`CollectionId=1`、`WindowSize=50`、`Options`（`FilterType=6` 三个月、`MIMESupport=1`、`BodyPreference Type=1 TruncationSize=50000`）。首次 202 封分 9 页（`MoreAvailable=1` 继续翻页），`sync_key=109`；二次同步 `adds=0 pages=1`。
- **空响应体**：Sync 一轮无任何命令时可能返回 HTTP 200 空 body（无 WBXML），按「无变化」处理，保留原 SyncKey。
- **无效 SyncKey**：传入无效/过期 SyncKey（如 `999`）→ HTTP 200，WBXML 中 `Sync/Collections/Collection{SyncKey="0", CollectionId="1", Status="3"}`（`Status=3` 表示 SyncKey 失效，需重置为 0 重新 bootstrap）。实现中视为 `is_sync_key_invalid`（3/4/9）。
- **正文形态**：同步返回的 `AirSyncBase.Body` 可能是 `Truncated=1`（需 ItemOperations Fetch 补全）或空 Data；全部 93 封缺正文的邮件都是 `smime.p7m` 附件（S/MIME 加密），普通邮件正文为纯文本（`Type=1`）或 HTML；部分 S/MIME 邮件 `Body` 为空但有 `smime.p7s` 签名附件。
- **本地库**：默认 `~/Library/Application Support/eas-cli/eas.db`（SQLite，bundled）；`body_state` 区分 none/partial/full，Fetch 补全后置 full；S/MIME 加密邮件不标记 full、不在 `read` 时自动联网 Fetch。
- **附件落盘**：默认 `~/Library/Application Support/eas-cli/attachments/<server_id>/<display_name>`，重名/路径穿越在文件名 sanitize（P4 实现）。
