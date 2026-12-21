# EAS 协议笔记

协议实测发现与实现约定（按阶段补充）。

## P2 实测（2026-12-22）

- **TLS**：`mail.example.com:443` 证书链可被 `ureq 2` 默认 `webpki-roots` 验证（`login` FolderSync 与 `folders` 实测通过）；暂时不需要 `native-certs` / 系统信任库。
- **OPTIONS**：HTTP `OPTIONS https://{server}/Microsoft-Server-ActiveSync`，不带 Authorization/body；响应头 `MS-ASProtocolVersions` / `MS-ASProtocolCommands` 以逗号分隔。
- **业务请求**：`POST` 同 URL，query 顺序 `Cmd/User/DeviceId/DeviceType`（`@` 编码 `%40`）；headers `Authorization: Basic`、`Content-Type: application/vnd.ms-sync.wbxml`、`MS-ASProtocolVersion: 12.0`。ureq 禁用自动重定向（3xx 视为协议错误，避免 POST 变 GET）。
- **FolderSync(SyncKey=0)** 返回 7 个文件夹：`1` 收件箱(type 2)、`2` 草稿箱(3)、`3` 已发送(5)、`4` 已删除(4)、`5` 垃圾邮件(12)、`Contact:DEFAULT` CONTACTS(9)、`Event:DEFAULT` CALENDAR(8)。
- **配置/凭据**：默认 `~/.config/eas-cli/config.toml`（0600、原子替换）；Keychain 通用密码项 service=`eas-cli`、account=`{email}`；`EAS_PASSWORD` 优先于 Keychain。
- **交互输入**：`stty -echo` + DropGuard/self-pipe 信号处理，确保 SIGINT/SIGTERM/panic 后恢复终端回显（退出码 130/143）。
