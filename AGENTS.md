# AGENTS.md — eas-cli 协作规则

本仓库的所有编码 agent（omp 开发、Claude 审查）必须遵守本文件。协调者（主控）负责分派阶段、裁决评审意见、跑最终验收与 git 提交。

## 项目

- Rust CLI `eas-cli`：macOS 下通过 EAS 12.0（ActiveSync）访问公司邮箱。
- 事实来源：`DESIGN.md`（协议 / 架构 / 存储 / CLI / S/MIME 设计）与 `PLAN.md`（P0–P9 阶段、任务与验收标准）。
- 只做主控任务书指定的当前阶段，不提前实现后续阶段内容；发现设计/计划有问题写进报告，不要擅自改 `DESIGN.md` / `PLAN.md`。

## 分工

- **开发（omp）**：按任务书实现 + 单测/夹具；完成后在回复中列出：改动文件、运行过的命令与实际结果、未解决点。
- **审查（Claude）**：只读审查 `git diff` 与任务书/验收标准，运行 `cargo test` / `cargo build` / `cargo clippy` 及离线验收；按 blocker / should-fix / nit 输出 findings。**不改代码**。
- **只有主控**执行 `git commit` / `git push` / 修改 `README.md`、`DESIGN.md`、`PLAN.md`（任务书明确要求时除外）。

## 安全与凭据

- 绝不把邮箱密码、Keychain 密码、pfx 密码、token、私钥写进代码、测试、日志、注释或提交；需要密码时只用环境变量或标准输入（如 `EAS_PASSWORD`）。
- 不读取用户的密码库/密码笔记，不调用 `obsidian`；不自行打开或导出 `.pfx` / `.p12` / 私钥文件。
- 测试默认**离线**：不发真实邮件、不访问真实服务器（包括公司邮箱网关），不做任何真实网络请求。
- spike 目录（`~/scratch/2026-12-21-eas-spike/responses/`）包含真实邮件内容，**不要整目录拷进仓库**；测试夹具只放脱敏或合成的最小样本（示例地址、空正文）。真实数据不入库。
- 不提交 `target/`、数据库、附件、证书/私钥（`.gitignore` 已列）。
- 不执行 `git push`。

## 工程约定

- Rust，`cargo fmt`、`cargo test` 全绿、`cargo build` 通过；尽量 `cargo clippy -- -D warnings` 零警告。
- 模块布局遵循 `DESIGN.md` §3.1；协议层与 IO/CLI 解耦；WBXML 编解码为纯函数，便于单测。
- 错误处理用 `thiserror` / `anyhow`；错误信息不得包含密码或 `Authorization` 头。
- 代码标识符用英文；注释/文档可用中文。
- 工作目录为唯一 checkout：`~/workspace/eas-cli`，不要另开 worktree / 拷贝修改。
