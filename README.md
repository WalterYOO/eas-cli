# eas-cli

用 Rust 写的 macOS 命令行邮件客户端，通过 **EAS 12.0**（ActiveSync）访问公司邮箱
（`alice@example.com` @ `mail.example.com`）。

- 设计文档：[DESIGN.md](DESIGN.md)
- 开发计划：[PLAN.md](PLAN.md)

## 当前状态

**设计阶段**（2026-12-22）。协议已由 Python spike 验证（FolderSync / Sync / ItemOperations / SendMail 全通），代码骨架尚未开始。

协议验证产物与笔记：`~/scratch/2026-12-21-eas-spike/`

## 为什么自己做

网易邮箱大师要求比 EAS 12.0 更新的协议版本，公司网关只提供到 12.0；macOS 自带 Mail 走的 EWS 端点 404；
IMAP/SMTP 只在公司内网可达。EAS 12.0 是外网环境下唯一可用的路径，而它的收发信命令集已够用。
