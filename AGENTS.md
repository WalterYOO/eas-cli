# AGENTS.md — eas-cli 协作规则

本仓库所有 agent（协调者、开发 worker、审查/测试 worker）都通过 Orca 协作，三个角色相互隔离：不同会话/上下文、不同 worktree、不同权限。**协调者与开发 worker 用 Claude；审查/测试 worker 用 Codex**。每个角色只做自己职责内的事。

## 项目

- Rust CLI `eas-cli`：macOS / Windows 下通过 EAS 12.0（ActiveSync）访问公司邮箱。
- 事实来源：`DESIGN.md`（协议 / 架构 / 存储 / CLI / S/MIME 设计）与 `PLAN.md`（P0–P13 阶段、任务与验收标准）。
- 只做主控任务书指定的当前阶段，不提前实现后续阶段内容；发现设计/计划有问题写进报告，不要擅自改 `DESIGN.md` / `PLAN.md`。

## 角色与隔离

| 角色 | 运行位置 | 可以做什么 | 不可以做什么 |
| --- | --- | --- | --- |
| **协调者（主控）** | 主 checkout `~/workspace/eas-cli`（`main` 分支）+ 本会话 | 写任务书；集成/提交 `main`；改 `README.md` / `DESIGN.md` / `PLAN.md` / `AGENTS.md`；跑联网与真实验收（凭据只经 env/stdin）；裁决审查 findings；创建/清理 worktree | 不直接替开发写实现代码（除非工作区外科小修并在记录中说明） |
| **开发 worker** | 任务书指定的 dev worktree（`~/orca/workspaces/eas-cli/…`，分支 `phase/pN`） | 按任务书改代码 + 单测/夹具；跑离线 `cargo` 检查；写报告：改动文件、命令与实际结果、未解决点 | 不 `git commit` / 不 `git push` / 不切分支 / 不改文档；不联网、不用真实凭据；不自评「审查通过」；不去别的 worktree |
| **审查/测试 worker（Codex）** | 任务书指定的 review worktree（基于待审 commit 新建） | 只读审查任务书指定的 diff/commit 与验收标准；独立跑离线 `cargo test/build/clippy/fmt`、离线验收；输出 blocker / should-fix / nit findings | 不改任何文件、不 `git commit`、不写文档；不看开发 worker 的对话或自评；不联网 |

- 每次派工都是**新开的独立 Orca worker 会话**（独立上下文）：协调者、开发 worker 用 Claude 会话；审查/测试 worker 用 Codex 会话。审查者只拿到任务书 + 代码 + 提交，拿不到开发过程。
- 协调者负责把审查 findings 裁决后发回开发 worker；修完重新提交给（新的）审查 worker 复审。
- 没有主控任务书时不要自行开工。

## 安全与凭据

- 绝不把邮箱密码、Keychain 密码、pfx 密码、token、私钥写进代码、测试、日志、注释或提交；需要密码时只用环境变量或标准输入（如 `EAS_PASSWORD`）。
- 不读取用户的密码库/密码笔记，不调用 `obsidian`；不自行打开或导出 `.pfx` / `.p12` / 私钥文件。
- 测试默认**离线**：不发真实邮件、不访问真实服务器（包括公司邮箱网关），不做任何真实网络请求。联网验收只由协调者在主 checkout 跑。
- spike 目录（`~/scratch/2026-12-21-eas-spike/responses/`）包含真实邮件内容，**不要整目录拷进仓库**；测试夹具只放脱敏或合成的最小样本（示例地址、空正文）。真实数据不入库。
- 不提交 `target/`、数据库、附件、证书/私钥（`.gitignore` 已列）。
- 不执行 `git push`。

## 工程约定

- Rust，`cargo fmt`、`cargo test` 全绿、`cargo build` 通过；`cargo clippy --all-targets -- -D warnings` 零警告。
- 模块布局遵循 `DESIGN.md` §3.1；协议层与 IO/CLI 解耦；WBXML 编解码为纯函数，便于单测。
- 错误处理用 `thiserror` / `anyhow`；错误信息不得包含密码或 `Authorization` 头。
- 代码标识符用英文；注释/文档可用中文。
- 工作目录以任务书指定 worktree 为准（`pwd` 确认），不要另开 worktree / 拷到别处改。
