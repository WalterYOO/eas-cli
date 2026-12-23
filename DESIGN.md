# eas-cli 设计文档

- 状态：草案 v0.3（2026-12-23）
- 配套文档：[PLAN.md](PLAN.md)（开发计划）
- 协议验证依据：`<local-spike-dir>/`（spike 脚本与抓包响应，2026-12-21 实测）

---

## 1. 背景与目标

### 1.1 背景

示例邮箱（`alice@example.com`）的 Exchange 网关（`mail.example.com`，`gateway`）只支持 **EAS 12.0**：

```
OPTIONS → 200
MS-Server-ActiveSync: 8.1
MS-ASProtocolVersions: 2.0,2.1,2.5,12.0
```

网易邮箱大师要求更新的 EAS 版本（日志：`Exchange server support version is too low`），macOS 自带 Mail 走 EWS 而服务器 `/EWS/Exchange.asmx` 为 404，IMAP/POP/SMTP 主机（`imap.example.com` 等）只在公司内网 DNS 可见。**EAS 12.0 是这台 Mac 在外网环境下唯一可用的协议**。

2026-12-21 的 spike 已用 Python 最小实现验证：`FolderSync`、`Sync`（含分页 / 3 个月过滤 / 正文 / 附件元数据）、`ItemOperations Fetch`（正文全文 + 附件二进制）、`SendMail`（raw MIME）全部可用，且**不需要 Provision**。

### 1.2 目标

用 Rust 写一个 macOS / Windows 命令行邮件客户端 `eas-cli`，通过 EAS 12.0 访问示例邮箱：

- 收信：文件夹列表、增量同步、列表查看、读全文、下附件
- 发信：纯文本 / HTML、带附件
- 本地缓存：SQLite，离线可看已同步内容，本地全文搜索
- 邮件状态：已读/未读、移动、删除（归档）
- S/MIME（P8）：收信解密/验签、发信签名+加密（macOS 钥匙串 / Windows 原生证书库；也支持 pfx + openssl）
- 草稿（P11）：在草稿箱创建、编辑、发送、删除草稿
- 读信展示（P15）：默认给人看的终端富文本视图、`--agent` 给 agent 的结构化视图、`--open` 在系统浏览器打开的完整可视化邮件（头信息 + 正文 + 附件 + 内嵌图片）

### 1.3 非目标

- 不做常驻 GUI / TUI 邮件客户端（纯 CLI，可选 `--json` 供脚本消费）；`--open` 只生成只读本地 HTML 预览页并在系统浏览器打开，不提供交互式邮件管理
- 不做 Markdown/富文本编辑、不做邮件撰写界面（发信仍走 `send` / `draft`）
- 不做日历、联系人同步（即使 FolderSync 里能看到 `CONTACT` / `CALENDAR` 文件夹）
- 不做 OAuth / NTLM / EWS / IMAP（只做 EAS 12.0）
- 不做通用 Exchange 客户端（针对这台服务器实测，但协议层保持通用，便于换服务器）
- 不追求 EAS 14.0+ 的功能（ComposeMail WBXML、Find、OOF 等）

---

## 2. 已验证的环境事实（spike 结论）

| 项目 | 值 / 结论 |
|---|---|
| 服务器 | `mail.example.com`（公网可达，经 `cdn-gateway`） |
| 端点 | `https://mail.example.com/Microsoft-Server-ActiveSync` |
| 认证 | HTTP Basic；用户名 `alice@example.com`；密码为 Obsidian 里的「专用密码」（macOS 16 位） |
| 协议版本 | `MS-ASProtocolVersion: 12.0` |
| Provision | **不需要**。FolderSync/Sync/ItemOperations/SendMail 直接 Status=1 |
| 命令集 | Provision, FolderUpdate, MoveItems, FolderDelete, SendMail, GetAttachment, SmartReply, FolderCreate, ResolveRecipients, SmartForward, Ping, Search, ItemOperations, MeetingResponse, GetItemEstimate, Sync, Settings, FolderSync |
| FolderSync | SyncKey=0 返回 7 个文件夹：收件箱(id=1, type=2)、草稿箱(2, type=3)、已发送(3, type=5)、已删除(4, type=4)、垃圾邮件(5, type=12)、CONTACTS(9)、CALENDAR(8) |
| Sync | SyncKey=0 先返回新 key（无邮件）；带 key 再请求返回 Add/Change/Delete；`WindowSize` 分页；`MoreAvailable` 标记未完 |
| 过滤 | `FilterType=6`（3 个月）生效：Inbox 171 封（2026-09-24 ～ 2026-12-21），`WindowSize=50` 4 页走完 |
| 正文 | `ApplicationData → AirSyncBase.Body { Type, EstimatedDataSize, Truncated, Data }`；截断后可用 `ItemOperations Fetch` + `TruncationSize` 取全文 |
| 附件 | `AirSyncBase.Attachments.Attachment { DisplayName, FileReference, EstimatedDataSize, IsInline, Method }`；`ItemOperations Fetch` 带 `FileReference` 返回 base64 `Data`（实测解出 2665 字节 PKCS7） |
| SendMail | 12.0 形态：`Cmd=SendMail&SaveInSentItems=1`，`Content-Type: message/rfc822`，body 为 raw MIME（CRLF）；成功 = HTTP 200 **空 body**；实测投递成功（Inbox Sync 里出现测试信） |
| 草稿（P11a 实测） | 草稿箱 id=2 type=3；`Sync Add` 只认 `AirSyncBase.Body{Type=4, Data=<完整 raw MIME>}`（单独 Email 字段/Type=1/2 被忽略）；服务器解析 MIME 得到 Subject/To/Cc/From/正文/HTML/附件（附件有 FileReference，Fetch 字节一致）；`Sync Change` 对草稿内容/附件 no-op（仅 Email.Read 生效）；编辑需 Add 新草稿 + Delete 旧草稿；Drafts 需 `FilterType=0`；Sync 不回传 Bcc；草稿默认 Read=1 / MessageClass=IPM.Note |
| 邮件正文承载格式抽样（2026-12-23，本地库 3493 封） | 非 S/MIME 1473 封（42.2%）、S/MIME 加密 1695 封（48.5%）、S/MIME 签名 325 封（9.3%）；附件 5199 个中内嵌图片（IsInline）2409 个（46.3%）。随机抽 35 封（30 Inbox + 5 Sent）+ 5 封 signed 检查：非加密样本 21/21 在 Fetch HTML 后 `html_state=full`（其中 15 封含 `<style>`、8 封含 `<table>`、5 封含 `<img>`，2 封实际是纯文本内容，如扫描通知）；S/MIME 加密样本当前 `read` 解密后只产出纯文本 `smime.body_text`（无 HTML 结构）；signed 样本 5/5 可取到完整 HTML（未配 `ca_file` 时验签 `verification_failed` 但正文可读）。结论：**HTML 是主要承载格式，纯文本是降级视图**；S/MIME 解密内层 HTML 是 P15 的前置缺口 |
| Search | 服务器对 `Search(Store=Mailbox)` 返回 `Status=3`，**不依赖它**；搜索走本地 SQLite |
| S/MIME | 部分邮件正文为空（`EstimatedDataSize=0`）+ 附件 `smime.p7m`（加密）；`security find-identity -v -p smime` 有 2 个有效身份 |
| 收件人证书 | `ResolveRecipients` + `CertificateRetrieval` 可从公司 GAL 取到 DER 证书：实测 `alice@example.com`、`bob@example.com`、`carol@example.com` 各返回 1 张（EXAMPLE-CA 签发、EKU 含 E-mail Protection、KeyUsage 含 Key Encipherment，有效期 2030/2031）；外部地址 `test@example.com` 无 Response 项。**每个收件人必须是一个单独的 `<To>` 元素**（把多个地址拼进一个 `<To>` 字符串时服务器只回 `Status=1`、没有 Response） |
| 其它观察 | 部分邮件正文是 HTML-only（text body 为空的情况需处理，见 §10 风险）；`DateReceived` 为 ISO-8601 UTC 字符串 |

> 抓包与最小实现：`<local-spike-dir>/spike.py` ~ `spike5.py`，响应样本在 `responses/*.wbxml` / `*.json`。这些文件含真实邮件内容，仅作本地参考，不进 git。

---

## 3. 总体架构

```
┌──────────────────────────── CLI (clap) ─────────────────────────────┐
│  login / folders / sync / list / read / search / attach / send ...  │
└───────────────┬─────────────────────────────────────────────────────┘
                │
        ┌───────▼────────┐        ┌──────────────────────────┐
        │  service 层     │───────▶│  store (SQLite: rusqlite) │
        │  sync engine    │        │  sync_state / message /   │
        │  send / read    │        │  attachment / folder      │
        └───────┬────────┘        └──────────────────────────┘
                │
        ┌───────▼────────────────────────────────────────────┐
        │  eas 协议层                                         │
        │   commands: foldersync / sync / itemops / sendmail  │
        │   models: Folder, SyncItem, Body, Attachment        │
        └───────┬────────────────────────────────────────────┘
                │
        ┌───────▼────────────┐        ┌──────────────────────┐
        │  wbxml codec       │        │  http transport      │
        │  tokens/writer/    │        │  ureq + Basic auth   │
        │  reader            │        │  query/headers/retry │
        └────────────────────┘        └──────────────────────┘
                │
        ┌───────▼────────┐   ┌───────────────┐   ┌──────────────┐
        │  mime (发信)    │   │  keychain 凭据 │   │  smime (P8) │
        └────────────────┘   └───────────────┘   └──────────────┘
```

### 3.1 代码目录规划

```
eas-cli/
├── Cargo.toml
├── README.md
├── DESIGN.md
├── PLAN.md
├── docs/
│   └── eas-notes.md          # 协议实测笔记（新发现随时记）
├── tests/
│   └── fixtures/             # 从 spike 拷来的干净 WBXML 夹具（脱敏，不含真实邮件）
└── src/
    ├── main.rs               # 入口：解析 CLI → 调 service → 渲染输出
    ├── cli.rs                # clap 定义、子命令、参数校验
    ├── config.rs             # config.toml、device_id、路径（macOS/Windows 双配置路径）
    ├── keychain.rs           # 取/存密码（macOS Keychain / Windows Credential Manager / EAS_PASSWORD）
    ├── terminal.rs           # （P10）控制台输入/信号（Unix / Windows 分平台；非渲染，与 render/text.rs 职责不同）
    ├── secure_fs.rs          # （P10）临时文件/目录安全权限（Unix 0700/0600 / Windows 每用户 ACL）
    ├── error.rs              # thiserror 错误类型 + 退出码
    ├── wbxml/
    │   ├── mod.rs
    │   ├── tokens.rs         # 各 codepage token 表（MS-ASWBXML）
    │   ├── writer.rs         # WBXMLWriter
    │   └── reader.rs         # WBXMLReader → 通用 DOM
    ├── eas/
    │   ├── mod.rs
    │   ├── transport.rs      # POST/OPTIONS、headers、重试、状态码
    │   ├── folder_sync.rs
    │   ├── sync.rs
    │   ├── item_ops.rs
    │   ├── send.rs
    │   ├── draft.rs          # （P11）Sync 草稿 Add/Delete 编码与 Responses/Add 解析（Body.Type=4 MIME）
    │   ├── resolve.rs        # （P8）ResolveRecipients：GAL 查收件人证书
    │   ├── ping.rs           # Ping 长轮询请求编码/响应解析（watch）
    │   ├── status.rs         # EAS Status 码 → 可读错误
    │   └── models.rs         # Folder / MailHeader / Body / Attachment
    ├── store/
    │   ├── mod.rs
    │   └── schema.rs         # 建表 / 迁移
    ├── service/
    │   ├── mod.rs
    │   ├── sync.rs           # 同步编排（bootstrap / 翻页 / 去重 / 存库）
    │   ├── read.rs           # 读信（lazy fetch 全文）
    │   ├── send.rs           # 发信编排（含签名/加密）
    │   ├── draft.rs          # （P11）草稿创建/替换式编辑/发送/删除编排（草稿箱 type=3）
    │   ├── watch.rs          # Ping 长轮询编排 + 变化文件夹增量 sync + 事件输出
    │   └── certs.rs          # （P8）收件人证书查找/校验/缓存
    ├── html_text.rs          # 纯函数 HTML → 可读文本（旧降级路径，保留兜底）
    ├── html_doc.rs           # （P15）纯函数 HTML DOM → 文档 AST/DocBlock（段落/列表/链接/表格/cid 图片/引用；rowspan/colspan 展开；纯解析不产出 HTML）
    ├── render/
    │   ├── mod.rs
    │   ├── text.rs           # （P15）human 终端富文本渲染（ANSI 样式、CJK 对齐表格、超宽降级；不叫 terminal.rs 以免与 src/terminal.rs 混淆）
    │   ├── agent.rs          # （P15）`--agent` 结构化 JSON（schema v1）序列化
    │   └── preview.rs        # （P15）`--open` 本地阅读页（净化后的原 HTML 在 sandbox iframe 内渲染；头信息栏/附件/内嵌图/cid 改写）
    ├── mime.rs               # 用 mail-builder 构建 MIME
    ├── smime.rs              # （P8）S/MIME 检测、解密/验签、签名、加密
    └── smime_windows.rs      # （P10）Windows 原生证书库 CMS 后端（CryptoAPI 薄封装）
```

### 3.2 依赖选型

| 用途 | crate | 说明 |
|---|---|---|
| CLI | `clap`（derive） | 子命令 + 帮助信息 |
| HTTP | `ureq` | 阻塞式、体积小；用系统证书/rustls；单命令一次请求，无需 async |
| 数据库 | `rusqlite`（`bundled` feature） | 免系统 sqlite 依赖 |
| JSON/配置 | `serde`、`serde_json`、`toml` | `--json` 输出、config |
| 时间 | `chrono`（serde） | 解析 `DateReceived` 的 ISO-8601，本地时区显示 |
| MIME 构建 | `mail-builder` | 组装发信 MIME（multipart、附件、UTF-8 header 编码） |
| MIME 解析 | `mail-parser`（按需） | 解析/提取正文片段（如 HTML→text 兜底） |
| 凭据 | macOS：`security` CLI；Windows：`windows-sys` Credential Manager | macOS login keychain / Windows 凭据管理器通用凭据项 |
| Base64 | `base64` | 附件 Data 解码 |
| 错误 | `thiserror`（库层）+ `anyhow`（main） | |
| 路径 | `dirs` | 配置/数据目录 |
| 平台 API（仅 Windows） | `windows-sys` | 凭据管理器、控制台输入/信号、`crypt32` 原生证书库 CMS；P15 需新增 `Win32_UI_Shell`（`ShellExecuteW` 打开预览页）等必要 feature |
| 平台 API（仅 Unix） | `libc` | `target.'cfg(unix)'.dependencies`；信号/self-pipe/poll |
| HTML DOM/AST（P15） | `html5ever`（或等价的 HTML5 DOM 解析器，如经 `scraper`） | 解析 `body_html`/内层 HTML 建 DOM；自研 `html_doc.rs` 的 AST 与 allowlist 净化，避免正则解析；依赖版本固定在 `Cargo.toml`/`Cargo.lock` |
| CSS 净化（P15） | `cssparser`（可选，或自研受限声明解析） | 仅解析并保留样式白名单声明，拒绝 `@import`/`url()`/`expression()` 等；解析失败丢弃该声明 |
| CJK/终端宽度（P15） | `unicode-width`、`terminal_size`（或平台 API 封装） | 终端表格列宽/East Asian Width；非 TTY/获取失败回退 100 列 |
| 浏览器启动（P15） | macOS `open` 子进程；Windows `ShellExecuteW`（`windows-sys`）；Linux 可选 `xdg-open` 子进程 | 失败不影响页面生成，输出本地路径；Linux 为 best-effort、不在 P15 验收范围 |

> 不引入 tokio/reqwest：串行 CLI 用不上 async，`ureq` 足够且编译快。
> Windows 构建需要 MSVC Build Tools（`rusqlite` bundled 与 `ring`/rustls 需要 C 编译器）。
> **P15 新依赖离线流程**：开发 worker 必须离线 `cargo --offline --locked`，因此由协调者在实现前一次性联网添加/确认新 crate、更新 `Cargo.toml`/`Cargo.lock`，并把 crate 预热到本地 cargo 缓存或提交 vendor 配置；开发阶段不再改依赖版本。若某依赖无法离线获取，则改用已锁定依赖或纯 std 实现（DOM 解析/净化不得退化为正则）。

---

## 4. 协议层设计

### 4.1 HTTP 传输（`eas::transport`）

**通用请求**（所有 WBXML 命令）：

```
POST https://{server}/Microsoft-Server-ActiveSync
     ?Cmd={Command}&User={urlencode(email)}&DeviceId={device_id}&DeviceType={device_type}
Headers:
  Authorization: Basic base64("{email}:{password}")
  Content-Type: application/vnd.ms-sync.wbxml
  MS-ASProtocolVersion: 12.0
Body: WBXML 字节流
```

**SendMail（12.0 特例）**：

```
POST ...?Cmd=SendMail&User=...&DeviceId=...&DeviceType=...&SaveInSentItems=1
Headers:
  Content-Type: message/rfc822
  MS-ASProtocolVersion: 12.0
Body: 完整 raw MIME（CRLF 换行）
成功：HTTP 200，空 body
```

**DeviceID / DeviceType**：首次 `login` 时生成并写入 config（如 `eas-cli-<8位hex>`，≤32 字符字母数字；DeviceType 固定 `eascli`）。同一设备重装/重建要保留 device_id，否则同步状态作废。

**重试策略**：
- 仅对**幂等**命令自动重试：`FolderSync`、`Sync`、`ItemOperations Fetch`、`OPTIONS`（5xx / 网络超时 → 指数退避，最多 3 次）
- `SendMail`、以及 P6 的 `Change/Delete/MoveItems` **不自动重试**，失败直接把错误返回给用户
- 超时默认 30s（`Ping` 若做则单独配置）

**HTTP 错误映射**：
- 401/403 → 认证失败（提示重新 `login` 或检查专用密码）
- 200 + 空 body → 对 SendMail 是成功；对其它命令视为异常/空响应（Sync 某些空集合情况可视为无变化，需逐命令判断）
- 5xx → 服务器临时错误；4xx → 协议/参数错误，打印响应 body 便于排查

### 4.2 WBXML 编解码（`wbxml`）

MS-ASWBXML 子集：EAS 用 WBXML 1.3，无字符串表，字符串用 `STR_I` 内联。

**文档头（4 字节）**：`03 01 6A 00`
= version 1.3、public id 1（单字节 `0x01`）、charset 0x6A (UTF-8)、string table 长度 0。

**全局 token**：

| 字节 | 含义 |
|---|---|
| `0x00` | SWITCH_PAGE，后跟 1 字节 codepage |
| `0x01` | END |
| `0x03` | STR_I（UTF-8 字符串，NUL 结尾） |
| `0xC3` | OPAQUE（后跟 mb_uint 长度 + 原始字节，用于 MIME 等二进制） |

**元素 token**：`token | 0x40` 表示有内容（子元素或文本），无内容则不带 0x40。写端维护当前 codepage，切换时输出 `00 <page>`；初始页按 0（AirSync）处理，不额外发 switch。

**多字节长度（mb_uint）**：大端 7-bit 分组，除最后一个字节外最高位置 1（例：128 → `81 00`）。

**Writer 设计**：类似 `spike.py` 的树式 builder——
```rust
let mut w = WbxmlWriter::new();
w.tag(Page::AirSync, "Sync", &[], |w| {
    w.tag(Page::AirSync, "Collections", &[], |w| { ... });
});
```
或等价的 `Node` 树结构 + `encode(&Node) -> Vec<u8>`（推荐：先构造 `WbxmlNode` 树，方便测试与复用）。

**Reader 设计**：解析成通用 DOM：
```rust
enum WbxmlValue { Text(String), Opaque(Vec<u8>), None }
struct WbxmlNode { page: u8, token: u8, name: Option<&'static str>, value: WbxmlValue, children: Vec<WbxmlNode> }
```
上层按「页面 + 名字」取字段（`find("AirSync.SyncKey")`），未知 token 保留数字、不崩溃。

**需要的 codepage / token 表**（MD-ASWBXML 真实值）：

| page | 名称 | 用途 | 本期是否必需 |
|---|---|---|---|
| 0 | AirSync | Sync 请求/响应、Options、Status | ✅ |
| 2 | Email | 邮件头字段（Subject/From/To/Cc/DateReceived/Read/Importance 等） | ✅ |
| 7 | FolderHierarchy | FolderSync / 文件夹元数据 | ✅ |
| 17 | AirSyncBase | BodyPreference、Body、Data、Attachments、FileReference 等 | ✅ |
| 20 | ItemOperations | Fetch 正文/附件 | ✅ |
| 21 | ComposeMail | SendMail（14.0+ 才用 WBXML 包装；12.0 用 raw MIME，表可留作扩展） | 备用 |
| 5 | Move | MoveItems（P6：移动邮件） | P6 |
| 13 | Ping | 长轮询新邮件（watch，P9 可选） | ✅（watch） |
| 14 | Provision | 该服务器不需要；保留以减少换服务器时的改动 | 备用 |
| 15 | Search | 服务器返回 Status=3，不用 | ❌ |

完整 token 表从 MS-ASWBXML 规范抄录（参考实现：`pyactivesync` 的 `_codepages.py`，已核对）。

**测试**：用 spike 抓到的 `responses/*.wbxml` 做 golden fixture——解码→关键字段断言；以及 writer 编码字节级单测（拿实测请求字节比对）。

### 4.3 命令设计

#### FolderSync（文件夹列表）

请求（SyncKey=0 拿全量）：
```xml
<FolderSync xmlns="FolderHierarchy"><SyncKey>0</SyncKey></FolderSync>
```
响应解析：`FolderHierarchy.Status`、`SyncKey`、`Changes.Add{ServerId, ParentId, Type, DisplayName}`。

文件夹 Type：2=Inbox、3=Drafts、4=Deleted、5=Sent、12=Junk、8=Calendar、9=Contacts。

> 增量 FolderSync（带上次 SyncKey）本期不做，`sync --folders` 直接用 key=0 覆盖本地文件夹表。

#### Sync（邮件同步，核心）

**两段式**：
1. `SyncKey=0` → 响应只回一个新 SyncKey（或直接给数据，视服务器），存下 key
2. 用该 key 再请求 → 返回 `SyncKey` + `Collections/Collection{ SyncKey, CollectionId, Status, Commands }`

请求体（带选项）：
```xml
<Sync xmlns="AirSync">
  <Collections>
    <Collection>
      <SyncKey>{sync_key}</SyncKey>
      <CollectionId>{folder_server_id}</CollectionId>
      <WindowSize>25</WindowSize>
      <Options>
        <FilterType>6</FilterType>            <!-- 3 个月 -->
        <MIMESupport>0</MIMESupport>
        <BodyPreference xmlns="AirSyncBase">
          <Type>1</Type>                      <!-- 1 = plain text -->
          <TruncationSize>8000</TruncationSize>
          <AllOrNone>0</AllOrNone>
        </BodyPreference>
      </Options>
    </Collection>
  </Collections>
</Sync>
```

响应解析：
- `SyncKey`（每响应新 key，必须持久化）
- `MoreAvailable` 存在 → 继续用新 key 循环请求，直到消失（或用户 `--limit-pages` 限制）
- `Commands.Add` / `Commands.Change`：`ServerId` + `ApplicationData`（Email 页面字段 + `AirSyncBase.Body` + `AirSyncBase.Attachments`）
- `Commands.Delete`：`ServerId`（从本地删/标记）

**错误处理**：`Status != 1` 时，把 Status 转可读错误；若是 sync key 失效类错误 → 清掉该文件夹 sync_state 并重新 bootstrap（一次），仍失败则报错。

**字段映射（Email 页）**：`Subject`(0x14)、`From`(0x18)、`To`(0x16)、`Cc`(0x17)、`DateReceived`(0x0F)、`Read`(0x15)、`Importance`(0x12)、`MessageClass`(0x13)、`DisplayTo`(0x11) 等。

**正文（AirSyncBase）**：`Body.Type`（1=纯文本）、`Body.EstimatedDataSize`、`Body.Truncated`、`Body.Data`。`Truncated=1` 或 `Data` 缺失且 `EstimatedDataSize>0` → 标记 `body_state=partial`，`read` 时再 `ItemOperations Fetch` 取全文。

**附件（AirSyncBase）**：`Attachments.Attachment` 的 `DisplayName`、`FileReference`、`EstimatedDataSize`、`IsInline`、`Method`、`ContentId`。

#### ItemOperations Fetch

取正文全文：
```xml
<ItemOperations xmlns="ItemOperations">
  <Fetch>
    <Store>Mailbox</Store>
    <CollectionId xmlns="AirSync">{folder_id}</CollectionId>
    <ServerId xmlns="AirSync">{server_id}</ServerId>
    <Options>
      <BodyPreference xmlns="AirSyncBase">
        <Type>1</Type>
        <TruncationSize>50000</TruncationSize>
        <AllOrNone>0</AllOrNone>
      </BodyPreference>
    </Options>
  </Fetch>
</ItemOperations>
```
取附件（用 Sync 给的 FileReference）：
```xml
<ItemOperations xmlns="ItemOperations">
  <Fetch>
    <Store>Mailbox</Store>
    <FileReference xmlns="AirSyncBase">{file_reference}</FileReference>
  </Fetch>
</ItemOperations>
```
响应：`ItemOperations.Status`、`Response.Fetch.Status`、`Properties` 里的 `Body.Data`（或附件 `ItemOperations.Data` base64）。注意 `CollectionId`/`ServerId` 在 AirSync 页，`FileReference` 在 AirSyncBase 页。

#### SendMail（12.0）

- 组装 RFC 5322 MIME（`From`/`To`/`Subject`/`Date`/`Message-ID`/`MIME-Version`/`Content-Type`/`Content-Transfer-Encoding`），CRLF 行尾
- 附件用 `multipart/mixed`；正文 UTF-8；中文 subject 用 RFC 2047 编码（`mail-builder` 自动处理）
- 以 raw `message/rfc822` POST，查询串带 `SaveInSentItems=1`
- 成功判据：HTTP 200（空 body）

#### Ping（watch 长轮询，P9 可选，已实现）

请求（WBXML page 13；`HeartbeatInterval` 合法范围实测 `60..=8000` 秒）：

```xml
<Ping>
  <HeartbeatInterval>60</HeartbeatInterval>
  <Folders>
    <Folder><Id>1</Id><Class>Email</Class></Folder>
  </Folders>
</Ping>
```

响应 `Ping.Status`：
- `1`：心跳内无变化（服务端挂满 HeartbeatInterval 才返回）；
- `2`：有变化，`Ping.Folders/Folder` 的直接文本是变化 folder 的 server_id 列表；
- `5`：心跳非法（可带 `Ping.HeartbeatInterval` 建议值）；
- 未知 folder id 不报错，服务端挂满心跳返回 1。

`watch` 行为：
- 先解析 `-f`/`--all`/默认收件箱目标（本地 DB；顺序去重），再取 Keychain 凭据、发请求；
- Ping 用独立 Transport，读超时 `heartbeat + 15s`；`idempotent=false` 不自动重试；
- `Status=2` 只对同时在监听集合内的 folder 逐个调用增量 `sync`（复用 `sync_folders_with_progress`）；
  无可同步 folder 时 `--once` 报 `no_changes`、循环模式 1s 短退避避免忙循环；
- 循环模式只对 Ping 的 `Error::Network` 指数退避重试（2s→30s，成功重置），认证/协议/配置错误直接退出；
- `--once` 跑一轮即退出；`--json` 输出 NDJSON（`started` / `sync` / `once` 无变化时的 `no_changes`），每行 flush；
- 已知：Ping 的 HTTP 5xx 按非幂等请求失败退出；每个变化 folder 各自触发一次 `FolderSync` 刷新。

#### 后续命令（P6 / P9；这里先记录格式）

- **标记已读/未读（P6）**：`Sync` 里发 `Commands.Change{ ServerId, ApplicationData{ Email.Read=0/1 } }`
- **删除（P6）**：`Sync` 里发 `Commands.Delete{ ServerId }`（配 `DeletesAsMoves=1` 进已删除，或 `0` 永久删）
- **移动（P6）**：`MoveItems`（page 5）：`MoveItems.Move{ SrcMsgId, SrcFldId, DstFldId }`
- **草稿（P11）**：见下方「草稿（P11）」小节

#### 草稿（P11）

**P11a 实测结论（2026-12-23）**：本服务器（EAS 12.0 header）的草稿写入必须用 **`Sync Add` + `AirSyncBase.Body{Type=4, Data=<完整 RFC 822 MIME, CRLF>}`**。单独发送 `Email` 字段或 `Body.Type=1/2` 的 `Data` 会被忽略（Add 返回 Status=1，但 Sync 读回是空草稿）；`Body.Type=4` 时服务器解析 MIME，Subject/To/Cc/From/正文/HTML/附件都正常落库。`Sync Change` 对草稿内容/附件不生效（返回 item Status=1 但内容不变，仅 `Email.Read` 生效），因此编辑必须用 **替换式：Sync Add 新草稿 → Sync Delete 旧草稿**。详见 `docs/eas-notes.md` P11a 小节。

**文件夹与 SyncKey**
- 草稿箱按 Folder Type=3 解析（不写死 server_id=2；当前服务器 server_id=2）。
- Drafts 同步固定 `FilterType=0`（实测：FilterType=6 只返回 2/7 封，>3 个月草稿被隐藏），不受 `[sync] filter_type` 影响；`sync --all` 对草稿箱也用 0。
- 草稿操作要求本地有该文件夹 `sync_state.sync_key`；缺失时先 bootstrap（`SyncKey=0` 取新 key）再执行变更；不做全量翻页。
- 变更请求沿用 P6 形态：`Sync/Collections/Collection{SyncKey, CollectionId, DeletesAsMoves, GetChanges=0, Commands}`。
- 变更请求（Add/Delete）非幂等、不自动重试；`Collection/Status=3`（SyncKey 失效，实测返回 `SyncKey=0`）时直接报错并提示先 `sync -f 草稿箱`，不重放 Add。成功后保存响应中的新 SyncKey（实测变更响应常返回原 key，后续增量 Sync 才递增）。
- 实测变更响应：`Responses/{Add,Delete}{ClientId?, ServerId, Status}`；`Collection/Status` 与顶层 Status（若有）必须为 1；逐项 `Status=1` 且 `ServerId` 非空才算成功。失败逐项可能无 `ServerId`（如 Status=5）；失败不写本地。
- 客户端自己的 Add 可在下一次增量 Sync 读回（作为 `Commands.Add`）；Delete 不会在增量 Sync 中回传 Delete 事件，本地需直接删行。

**Add（新建草稿，Body.Type=4 MIME）**
```xml
<Sync xmlns="AirSync"><Collections><Collection>
  <SyncKey>{key}</SyncKey><CollectionId>{drafts_server_id}</CollectionId>
  <DeletesAsMoves>0</DeletesAsMoves><GetChanges>0</GetChanges>
  <Commands><Add>
    <ClientId>{uuid}</ClientId>
    <ApplicationData>
      <Body xmlns="AirSyncBase">
        <Type>4</Type>                  <!-- MIME；服务器解析完整邮件 -->
        <Data>{完整 RFC822 MIME，CRLF}</Data>
      </Body>
    </ApplicationData>
  </Add></Commands>
</Collection></Collections></Sync>
```
- MIME 用现有 `mime::build_mail` 构造：From=账号邮箱，To/Cc/Subject/Date/Message-ID/MIME-Version、正文（纯文本或 HTML）、附件（`multipart/mixed`）。CLI 不提供草稿 Bcc：服务器 Sync 不返回 Bcc（MIME 里的 Bcc 头虽被 Add 接受，但无法读回/往返）。
- 服务器实测：允许无 To/Cc、空 Subject、无 From（CLI 始终写 From=账号邮箱）；空 To/Cc/Subject/Body 字段要以 MIME 中对应头/正文表示；无 Body 的 Add 逐项 Status=5。
- Add 响应 `Responses/Add{ClientId, ServerId, Status}`（带 ClientId 时服务器回显），按 ClientId 匹配；`Status=1` 且非空 `ServerId` 才成功。
- 新建后执行一次 Drafts 增量 Sync（用变更响应返回 key）读回服务器规范化结果（含附件 `FileReference`/`EstimatedDataSize`、`DateReceived`、`Read=1`、`MessageClass=IPM.Note`、To 合并为逗号串等）并写本地；若这次 Sync 失败：草稿已创建，输出 `server_id` + warning，不重试 Add（本地行可先按请求写入，等下次 `sync` 校正）。
- 附件：MIME `multipart/mixed` 支持；Sync 返回 `AirSyncBase.Attachments`（DisplayName/FileReference/EstimatedDataSize/Method=1/IsInline）；`ItemOperations Fetch` 取回字节与上传一致（EstSize 与实际字节数可能相差 1 字节，与 P4 一致）。
- 草稿默认 `Read=1`（即使 MIME/ApplicationData 未设 Read）；`DateReceived` 为服务器创建时间；`From` 取 MIME 的 From，缺省时为空。

**Edit（替换式编辑）**
- EAS `Sync Change` 实测对草稿 Subject/To/Cc/Body/附件全部不生效（字段式、MIME 式、带/不带 ClientId、带/不带 GetChanges 均返回 item Status=1 但 Sync 读回原值；只有 `Email.Read` 生效），因此不使用 Change。
- 流程（全量替换）：
  1. 解析草稿箱目标，读取本地草稿；正文不全时按既有 Fetch 逻辑补全；需要保留的现有附件从 `local_path` 或 `ItemOperations Fetch` 取字节。
  2. 按合并后的字段构造完整新 MIME（To/Cc/Subject/正文/HTML/附件），执行 Sync Add（同新建，带新 ClientId）。
  3. Add 成功后立即 Sync Delete 旧 ServerId（`DeletesAsMoves=0`）。
  4. 本地：删除旧行，增量 Sync Drafts 读回新行（或先写新行再同步）；若清理旧草稿失败，见下方部分失败语义。
- 字段语义：`--to/--cc/--subject/--body` 省略表示不变，空字符串/空列表清空；`--html`/`--text` 切换正文类型（默认保持原类型）；附件：未给 `--attach` 保留现有附件，`--attach PATH` 替换全部附件，`--no-attach` 清空。没有任何修改时拒绝并报输入错误。
- 部分失败（替换式编辑特有）：
  - Add 新草稿失败：旧草稿保持不变，直接报错。
  - Add 成功但 Delete 旧草稿失败：**退出码 0**，输出 `server_id`（新草稿）、`old_server_id`、`old_draft_deleted=false` + warning，保留本地旧行并写入新行；不重试 Add（避免多份草稿）；提示手动 `draft delete <旧>`。
- 因为 ServerId 会变化，成功后本地映射/顺序序号以新行为准（`sync -f 草稿箱` 可再校正）。

**Delete（删除草稿）**
- `Commands/Delete{ServerId}`，固定 `DeletesAsMoves=0` 永久删除（实测 `DeletesAsMoves=1` 会把草稿移入 Trash/已删除并生成 `4:<后缀>`；草稿删除不进已删除）。`draft delete` 与 `draft send`/替换式编辑清理共用。
- 响应 `Responses/Delete{ServerId, Status}` 校验同 Add；成功后直接删除本地行及附件（服务器不在增量 Sync 回传 Delete 事件），保存新 SyncKey。

**正文/HTML 读取**
- 草稿 Sync（`BodyPreference Type=1`）返回纯文本（HTML 草稿会被服务器转换为纯文本，如 `<b>html</b>` → `hello html draft`）；`ItemOperations Fetch`：Type=1 返回纯文本，Type=2 对 HTML 草稿返回原始 HTML，对纯文本草稿返回原文（不包装 HTML）。
- Sync 的 `Body.Type` 只是请求的偏好类型（请求 Type=2 时纯文本草稿也标 Type=2），不能单独判定原生类型；`body_is_html` 在 CLI 创建/编辑时本地记录；对服务器上已有草稿，可通过比较 Fetch Type=1 与 Type=2 内容判定（不同→HTML），或在 `draft send/edit` 前按需 Fetch 并缓存 `body_html`。
- 长正文：Sync `TruncationSize=8000` 会截断（实测 20000 字符 Body Truncated=1、EstSize=20000、Data 7999），`read --fetch`/`draft send`/`draft edit` 需 Fetch 全文（Type=1/2，trunc 50000）后使用。

**Send（发送草稿）**
- EAS 12.0 无「发送已有草稿」命令；`draft send` 从本地/服务器草稿构造 `OutgoingMail`（From=账号邮箱，To/Cc 来自草稿，`--bcc` 仅本次发送，Subject/Body/HTML 来自草稿，附件取本地字节或 ItemOperations Fetch），复用 P5/P8 的 MIME 与 S/MIME 管线（`--sign/--encrypt/--pfx/--pfx-pass-stdin`、`[smime] default_mode`）。草稿在服务器上是明文/未签名内容，签名加密只在发送时做。
- 顺序：SendMail（非幂等、不重试）→ HTTP 200 后对草稿箱执行 Sync Delete（`DeletesAsMoves=0`）并删本地行。
  - SendMail 失败：草稿保留，直接返回错误（不删草稿）。
  - SendMail 成功但删草稿失败：**退出码 0**，输出 `sent=true, draft_deleted=false` + warning（错误原因与手动 `draft delete` 提示），保留本地行；严禁自动重试 SendMail 或把该情况当失败让脚本重跑（会重复发信）。
- 发送前至少要有 1 个收件人（To/Cc/`--bcc`），否则报输入错误且不调用 SendMail。
- `--dry-run`：只输出解析后的字段/收件人/附件元信息计划（Bcc 只显示数量），不联网、不取密码、不读 pfx/证书、不 Fetch 服务器附件。

### 4.4 同步状态机

```
sync(folder):
  key = store.get_sync_key(folder)          # 没有则 "0"
  loop (max_retries=3):
    resp = POST Sync(SyncKey=key, WindowSize, Options)
    match resp.Status:
      1:
        store.upsert_folders(...)
        store.upsert_messages(Adds/Changes)   # 以 (folder_id, server_id) 去重
        store.apply_deletes(Deletes)
        key = resp.SyncKey; store.save_sync_key(folder, key)
        if resp.MoreAvailable: continue      # 翻页
        break
      invalid_sync_key:
        store.clear_sync_key(folder); key = "0"; continue   # 重新 bootstrap 一次
      else: return error(status)
  store.update_folder_last_sync(folder, now)
```

要点：
- SyncKey 每次响应都会变；**先落库 key 再处理数据**（或同事务提交），避免中断后状态不一致
- `MoreAvailable` 翻页循环要设上限（防死循环），默认最多 40 页
- 新建文件夹不在本地 → 忽略或记警告（FolderSync 覆盖会补上）
- 正文保存策略：Sync 仍只取纯文本（`Type=1`，存 `body_text`）；HTML 版按需惰性获取并存 `body_html`/`html_state`（`ItemOperations Fetch` 用 `BodyPreference Type=2`，默认 truncation 500000）
- `read` 的 Fetch 策略按模式区分（权威规则见 §6.1.1）：
  - 旧模式 `--json`/`--html`/`--html --json` 保持既有行为：发现 `body_state=partial`/`missing` 时现场 `ItemOperations Fetch` 更新并落库；纯文本仍缺失/为空时回退 Fetch HTML，转成文本写回 `body_text` 并缓存 `body_html`；`--html` 缓存优先，`html_state != full` 或 `--fetch` 时刷新；`--html --fetch` 同时刷新纯文本与 HTML；服务器返回显式非 `Type=2` 的正文不写入 `body_html`
  - P15 新模式（默认 human/`--agent`/`--open`）以 HTML 为目标载体：即使 `body_text` 非空，`body_html` 缺失/为空或 `html_state != full` 时也 Fetch `Type=2` 并缓存；正文 Fetch 的认证/网络/协议失败按 §6.1.1 转 warning 并 exit 0，回退本地可用正文
- S/MIME 邮件：旧模式保持既有行为——加密（enveloped-data）自动不对加密外层 Fetch 正文/HTML、保留加密提示；opaque signedData 仍按 signed 流程处理，但展示以 eContent 为权威（忽略外部 Body）；顶层 detached 签名使用外部正文与签名附件验签。P15 新模式按 §6.1.1 的 CMS 结构与所在 MIME 层级矩阵路由（文件名 `smime.p7s` 不作为 detached 判据）：加密/顶层 opaque signedData 走权威内层且不对外层做 Type=2 Fetch、不回退外层；顶层 detached 签名走外层正文并展示验签结果。

---

## 5. 本地数据与配置

### 5.1 SQLite schema

数据库路径（按平台）：
- macOS：`~/Library/Application Support/eas-cli/eas.db`
- Linux：`$XDG_DATA_HOME/eas-cli/eas.db`（`dirs::data_dir()`）
- Windows：`%LOCALAPPDATA%\eas-cli\eas.db`（`dirs::data_local_dir()`；不用 Roaming，避免同步数据库/附件）

schema 版本记在 `PRAGMA user_version`（当前 v3；v1→v2 自动迁移新增 `body_html` / `html_state`，v2→v3 自动迁移新增 `body_is_html`，保留旧数据）。

```sql
CREATE TABLE IF NOT EXISTS account (
    id          INTEGER PRIMARY KEY,
    email       TEXT NOT NULL UNIQUE,
    server      TEXT NOT NULL,
    device_id   TEXT NOT NULL,
    device_type TEXT NOT NULL DEFAULT 'eascli',
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS folder (
    id          INTEGER PRIMARY KEY,
    account_id  INTEGER NOT NULL REFERENCES account(id),
    server_id   TEXT NOT NULL,
    parent_id   TEXT NOT NULL DEFAULT '0',
    name        TEXT NOT NULL,
    type        INTEGER NOT NULL DEFAULT 0,
    last_sync   TEXT,
    UNIQUE(account_id, server_id)
);

CREATE TABLE IF NOT EXISTS sync_state (
    folder_id   INTEGER PRIMARY KEY REFERENCES folder(id),
    sync_key    TEXT NOT NULL,
    updated_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS message (
    id              INTEGER PRIMARY KEY,
    folder_id       INTEGER NOT NULL REFERENCES folder(id),
    server_id       TEXT NOT NULL,
    subject         TEXT,
    from_addr       TEXT,
    to_addrs        TEXT,
    cc_addrs        TEXT,
    received_at     TEXT,            -- ISO-8601 UTC
    read            INTEGER NOT NULL DEFAULT 0,
    importance      INTEGER NOT NULL DEFAULT 1,
    message_class   TEXT,
    body_text       TEXT,
    body_state      TEXT NOT NULL DEFAULT 'missing',  -- missing | partial | full
    body_html       TEXT,                              -- 按需 Fetch 的 HTML 正文（schema v2）
    html_state      TEXT NOT NULL DEFAULT 'missing',   -- missing | partial | full（schema v2）
    body_is_html    INTEGER NOT NULL DEFAULT 0,        -- 正文是否 HTML（CLI 创建草稿时记录；服务器草稿按 Fetch Type 1/2 比较补全；schema v3）
    has_attachments INTEGER NOT NULL DEFAULT 0,
    smime           TEXT,            -- NULL | 'encrypted' | 'signed'
    UNIQUE(folder_id, server_id)
);

CREATE TABLE IF NOT EXISTS attachment (
    id            INTEGER PRIMARY KEY,
    message_id    INTEGER NOT NULL REFERENCES message(id) ON DELETE CASCADE,
    display_name  TEXT,
    file_reference TEXT NOT NULL,
    size          INTEGER,
    is_inline     INTEGER NOT NULL DEFAULT 0,
    content_id    TEXT,
    local_path    TEXT
);

CREATE INDEX IF NOT EXISTS idx_message_folder_date ON message(folder_id, received_at DESC);

-- 收件人 S/MIME 证书缓存（ResolveRecipients 结果 + 从签名邮件里提取的）
CREATE TABLE IF NOT EXISTS cert_cache (
    id          INTEGER PRIMARY KEY,
    email       TEXT NOT NULL,          -- 小写
    cert_der    BLOB NOT NULL,          -- X.509 DER
    not_before  TEXT,
    not_after   TEXT,
    subject     TEXT,
    issuer      TEXT,
    source      TEXT NOT NULL,          -- 'gal' | 'signed_mail' | 'manual'
    fetched_at  TEXT NOT NULL,
    UNIQUE(email, cert_der)
);
```

搜索：MVP（P7）用 `LIKE`（`--search`）即可；需要 FTS5 时再加 `message_fts` 虚表（rusqlite bundled 支持 FTS5）。

附件本地存储：macOS 为 `~/Library/Application Support/eas-cli/attachments/<server_id_safe>/<display_name>`，Windows 为 `%LOCALAPPDATA%\eas-cli\attachments\<server_id_safe>\<display_name>`；下载时写入并在 `attachment.local_path` 记录。

### 5.2 配置文件

macOS / Linux 默认路径：`~/.config/eas-cli/config.toml`。Windows 支持两种配置路径（均可读取/保存）：
1. `%APPDATA%\eas-cli\config.toml`（canonical，`dirs::config_dir()`）
2. `%USERPROFILE%\.config\eas-cli\config.toml`（兼容路径）

解析顺序：`--config PATH` 显式覆盖 > 存在 `%APPDATA%` 路径则用它 > 否则存在 `~/.config` 路径则用它 > 都不存在时默认用 `%APPDATA%`（`login`/保存新建）。两者同时存在时使用 `%APPDATA%` 并在 stderr 提示一次。Windows 错误提示使用 `USERPROFILE`/`APPDATA` 而非 `HOME`。

配置内容示例（Windows 路径同样适用）：

```toml
[account]
email       = "alice@example.com"
server      = "mail.example.com"
device_id   = "eascli-3f9a2c1d"
device_type = "eascli"

[sync]
filter_type  = 6        # 3 个月
window_size  = 25
max_pages    = 40

[smime]                 # 可选；整段缺失时使用默认值（macOS 钥匙串 security cms / Windows 原生证书库）
pfx_path         = "/path/to/signer.pfx"  # 设置后优先 openssl 本地解密/验签（不弹钥匙串/证书库提示）
pfx_password_env = "EAS_PFX_PASSWORD"     # p12 密码从该环境变量读取，绝不入 config/DB/日志
ca_file          = "/path/to/chain.pem"   # 可选；未设置时验签用 -noverify 并标注未校验证书链
default_mode     = "sign_encrypt"         # 可选：plain | sign | encrypt | sign_encrypt（CLI --sign/--encrypt 覆盖）
cert_thumbprint  = "AABB..."              # 可选（Windows）；指定 CurrentUser\My 中 S/MIME 身份证书 SHA-1 指纹
```

### 5.3 凭据

- 密码只放系统凭据存储：macOS Keychain（通用密码项：service=`eas-cli`，account=`{email}`，`security` CLI）；Windows 凭据管理器（通用凭据：`TargetName = eas-cli:<email>`，`UserName = {email}`，持久化 `CRED_PERSIST_LOCAL_MACHINE`，密码按 UTF-16LE 存 blob）
- `eas-cli login` 交互输入（不回显）→ 写系统凭据存储；`--password-stdin` 供自动化
- 环境变量 `EAS_PASSWORD` 可覆盖（测试/脚本用，文档中注明不安全）
- 密码永不写入 config/db/日志；错误输出里对 Authorization 与密码做脱敏
- 密码来源（一次性引导）：密码管理器笔记中的「Mac 专用密码」（仅手动查阅）；客户端运行时不依赖该笔记

---

## 6. CLI 设计

```
eas-cli [--config PATH] [--json] <command> [args]

认证/配置
  login --email E --server HOST [--password-stdin] [--json]
                             校验/归一化参数，验证凭据（FolderSync）并写系统凭据库 + config（0600）；
                             同账号重复登录保留 device_id；交互式 TTY 不回显
  whoami                     显示当前账号 / 服务器 / device_id（不联网）

同步与查看
  folders [--json]           列出文件夹（server_id / 名称 / 类型 / 本地总数与未读数）
  sync [-f|--folder NAME] [--all] [--json] [-q|--quiet]
                             同步指定文件夹（默认收件箱）；--all 同步全部邮件文件夹；增量
  watch [-f|--folder NAME]... [--all] [--heartbeat 60] [--once] [--json] [-q|--quiet]
                             Ping 长轮询监听（心跳 60..=8000s）；有变化时对变化文件夹增量 sync；
                             --json 输出 NDJSON（started/sync/no_changes）；--once 跑一轮即退出
  list [-f inbox] [--unread] [-n 20] [--search TEXT] [--reverse] [--json]
                             列出本地缓存的邮件（默认按时间倒序；表格始终显示顺序序号 `#` 与本地 `id` 两列，
                             --id 兼容保留为无操作；--reverse 旧→新展示但不改序号；不联网）
  read [TARGET] [-f FOLDER] [--id] [--latest [--reverse]] [--fetch]
       [--json | --html [--json] | --agent | --open [--allow-remote] [--print-path]]
                             读邮件（P15 默认 human 终端富文本视图）；TARGET 默认文件夹内顺序序号（1=最新），
                             --latest 取最新（配 --reverse 取最旧），--id 按本地 id / ServerId 唯一前缀；
                             正文/HTML 按模式自动 ItemOperations 取全文（见 §6.1.1）；S/MIME 自动尝试解密/验签。
                             --agent 输出给 agent 的结构化 JSON（见 §6.1.4）；--html 输出原始 HTML 内容（兼容旧用法）；
                             --html --json 保持旧语义（输出含 body_html 的旧 JSON）；--json 单独保留旧原始 JSON 字段；
                             --open 生成完整本地预览页并在系统浏览器打开（见 §6.1.5）；--print-path 仅与 --open 同用，
                             生成页面但不启动浏览器、仅 stdout 输出 index.html 的绝对路径；--html --fetch 同时刷新纯文本与 HTML
  show [TARGET] [-f FOLDER] [--id] [--latest [--reverse]] [--json]
                             查看邮件元信息（seq/id/server_id/文件夹/地址/主题/状态/附件元信息；不输出正文、不联网）
  search <query> [-f FOLDER] [--unread] [-n 20] [--json]
                             本地搜索（subject/from/body，大小写不敏感，默认跨全部本地文件夹；仍输出本地 id）
  attachments <TARGET> [-f FOLDER] [--id] [--json]
                             列附件（display_name / size / file_reference）
  download <TARGET> <attach-id> [-f FOLDER] [--id] [-o PATH] [--json]
                             下载附件（默认存到 attachments 目录）

发信
  send --to A,B [--cc ...] [--bcc ...] --subject S
       [--body TEXT | --body-file F] [--html] [--attach F]...
       [--sign] [--encrypt] [--pfx PATH] [--pfx-password-stdin]
       [--dry-run] [--no-save-sent] [--json]
                             通过 EAS 12.0 SendMail 发送（raw MIME）；可选 S/MIME 签名/加密
  certs <email>... [--refresh] [--json]
                             查询收件人证书（缓存优先，未命中查 GAL 并写 cert_cache）

草稿（P11）
  draft new [--to A,B] [--cc ...] [--subject S]
       [--body TEXT | --body-file F] [--html] [--attach F]... [--json]
                             在草稿箱新建草稿（Sync Add + Body.Type=4 MIME）；字段至少提供一个；支持附件
  draft edit <TARGET> [--to ...] [--cc ...] [--subject S]
       [--body T | --body-file F] [--html|--text]
       [--attach F]... [--no-attach] [--id] [--json]
                             替换式编辑草稿（Add 新 MIME 草稿 + Delete 旧草稿；Change 不生效）；省略字段不变，
                             空字符串/空列表清空；未给 --attach 保留现有附件，--attach 替换全部，--no-attach 清空
  draft send <TARGET> [--bcc ...] [--sign] [--encrypt] [--pfx PATH] [--pfx-pass-stdin]
       [--dry-run] [--id] [--json]
                             发送草稿（复用 SendMail/MIME/S-MIME 管线；支持草稿附件；成功后永久删除草稿）
  draft delete <TARGET> [--id] [--json]
                             永久删除草稿（Sync Delete，DeletesAsMoves=0）

状态变更（P6）
  mark <TARGET> --read|--unread [-f FOLDER] [--id] [--json]
  move <TARGET> <folder> [-f FOLDER] [--id] [--json]
  delete <TARGET> [--permanent] [-f FOLDER] [--id] [--json]

S/MIME（P8）
  smime show <TARGET> [-f FOLDER] [--id] [--json]
                             解密/验签后显示（macOS 钥匙串 / Windows 证书库身份，或 [smime] pfx_path + 环境变量密码）
```

设计约定：
- **顺序序号（seq）是默认定位方式**：文件夹内按 `received_at DESC, id DESC` 的 1-based 排名（最新 = 1），随本地同步/状态变化动态重排；默认文件夹为收件箱。`list` 表格同时显示 `#`（seq）与本地 `id` 列，`show` 可查 seq ↔ 本地 id 等元信息。`--id` 走原有解析：纯数字优先本地 `message.id`，否则 `ServerId` 唯一前缀（不唯一时报错并列出候选）；`search` 仍输出本地 id。
- 默认 `human` 输出（对齐表格），`--json` 输出结构化字段；`read` 的默认 human 输出现为终端富文本视图（P15），解析旧文本输出的脚本应改用 `--json`（旧原始字段）或 `--agent`（语义结构化输出）
- `read` 展示模式兼容矩阵（未列出的组合一律用法错误退出 2）：
  - 默认（无展示 flag）= P15 human 终端富文本；
  - `--agent` 单独使用（与 `--json`/`--html`/`--open` 互斥）；
  - `--open` 可与 `--allow-remote`、`--print-path` 组合（与 `--json`/`--agent`/`--html` 互斥；`--allow-remote`/`--print-path` 仅与 `--open` 同用）；
  - `--html` 单独使用 = 旧原始 HTML 输出；**`--html --json` 必须保留旧语义**（输出含 `body_html` 的旧 JSON，`src/main.rs` 现有 `--json` 优先路径，README/tests 已覆盖）；
  - `--json` 单独使用 = 旧原始 JSON；`--fetch`、`--id`、`-f`、`--latest/--reverse` 可与任一合法模式组合
- 退出码：0 成功；1 一般/配置/数据库/输入错误；2 用法错误（clap）；3 认证失败；4 网络错误；5 协议/WBXML/服务器 Status 错误；130/143 被 SIGINT/SIGTERM 中断
- 全局选项：`--config PATH`、`--json`（错误写 stderr，不污染 stdout）、`-q/--quiet`（作用于 `sync`/`watch`）；`send --html` 表示正文按 text/html 发送（不是渲染选项）
- 草稿命令固定操作草稿箱（Type=3，不使用 `-f`）：`TARGET` 默认草稿箱内顺序序号（1=最新），`--id` 走既有规则；查看草稿用 `list -f 草稿箱` / `show -f 草稿箱` / `read -f 草稿箱`。`draft new/edit` 不支持 `--bcc`（EAS Sync 不回传 Bcc，无法往返），`--bcc` 仅 `draft send` 本次生效；`draft new/edit` 的 `--body`/`--body-file` 可省略（可只存收件人或主题）；`draft edit` 成功后 ServerId 会变化（替换式 Add+Delete），输出含新/旧 `server_id` 与 `old_draft_deleted`
- 不打印任何密码

---

### 6.1 read 双模式与 `--open`（P15）

**背景**：抽样确认公司邮件正文以 HTML 为主（§2）；纯文本 `body_text` 是降级视图（表格被摊平成一行一个 `|` 的竖排单元格，丢失行列关系；内嵌图片和样式全部丢失），既不适合人阅读也不适合 agent 理解。同时约 48.5% 的邮件是 S/MIME 加密的，现实现解密后只产出纯文本。P15 把读信输出拆成“给人看 / 给 agent 看 / 浏览器完整预览”三种明确模式：human 与 `--agent` 共享 HTML→AST 解析，`--open` 直接渲染净化后的原 HTML DOM；所有模式共享按模式的 HTML Fetch/内层 MIME 策略与文本净化。

#### 6.1.1 HTML Fetch 策略与数据流（P15 新模式）

- P15 三种新模式（默认 human、`--agent`、`--open`）**以 HTML 为目标载体**：
  - 非 S/MIME 邮件：当 `body_html` 缺失/为空或 `html_state != full` 时，即使 `body_text` 非空也通过 ItemOperations Fetch `BodyPreference Type=2` 取 HTML 并缓存（现有 `ensure_read_body`/`fetch_for_read_mode` 在 `body_text` 非空时提前返回的行为需按模式调整）；Fetch 成功用 HTML 渲染；正文 Fetch 的认证/网络/协议错误沿用现有 `read` 行为转为 warning 并 exit 0（`service/read.rs` 将 Fetch 错误转 warning、`run_read` 正常返回 0），回退本地可用正文（优先缓存 HTML/`body_text`；S/MIME 按 §6.1.6 用内层）并在 `warnings`/输出末尾标注；凭据解析失败但存在本地正文/HTML/S/MIME 时同样降级 exit 0，仅当没有本地可用内容时沿现有认证错误码非零退出；确实没有 HTML 的纯文本邮件按纯文本路径渲染。
  - S/MIME 路由按 **CMS 结构与所在 MIME 层级** 判定，`smime.p7s`/`smime.p7m` 只是容器名，不能作为 detached/opaque 判据：
    - 顶层加密（`enveloped-data`）或顶层 opaque signedData（CMS 签名结构内含 eContent，`smime-type=signed-data`）：解密/验签后使用其权威内层 MIME（§6.1.6），**不回退**外层缓存的 `body_text`/`body_html`；内层有 HTML 用内层 HTML，只有纯文本用内层纯文本并标 warning；不对外层做 Type=2 Fetch。
    - 顶层 detached 签名（无内嵌 eContent 的签名结构，如 `multipart/signed` 或外部正文 + 分离签名附件）：正文来自外层邮件，与普通非 S/MIME 邮件走相同的外层 HTML/纯文本 Fetch 与降级规则（`body_html` 缺失/为空或 `html_state != full` 时即使 `body_text` 非空也 Fetch Type=2），同时按 §8.1 用外层候选正文验签并展示验签状态；`verification_failed` 不影响展示正文，外层正文 Fetch 失败按上述 Fetch 降级处理。
    - 解密/验签后得到的内层 MIME 中若含 `multipart/signed` 或 opaque signedData，均按权威内层递归处理，不回退外层，也不按顶层 detached 处理。
  - `--fetch` 规则：非 S/MIME 与顶层 detached 签名强制重新 Fetch 外层 Type=2（detached 并重新验签）；顶层加密/opaque signedData 绝不发送外层 Type=2，且必须绕过本地 S/MIME 附件缓存（现有 `service/smime.rs` 本地 `local_path` 优先、`main.rs` 已有本地附件时不走网络的行为需在 `--fetch` 下调整），通过 ItemOperations 重取对应 `smime.p7m`/opaque `smime.p7s` 附件后重新解密/验签内层。重取或解密失败时：若旧附件解密结果可用则保留使用并给 warning，否则按 S/MIME 解密/验签失败展示错误/warning 并 exit 0；两种情况都**绝不回退外层缓存正文/HTML**。
  - `--html` / `--json` / `--html --json` 保持既有 Fetch 行为完全不变；`--html --fetch` 仍同时刷新纯文本与 HTML。
- 数据流：模式决定正文来源（外层 `body_html` 或 S/MIME 内层 HTML/文本）→ 取/解密（按需；缓存不把解密明文写库）→ 解析/净化 → 对应渲染器；`--open` 的渲染输入是净化后的原 HTML DOM，不是 `html_doc` 的 AST（见 §6.1.5）。
- 需要离线测试覆盖：“`body_text` 非空但 `body_html` 缺失/不完整”“HTML-only”“截断后 Fetch 成功/失败回退”“S/MIME 加密/顶层 opaque signedData 权威正文不回退外层 HTML”“解密后内层 multipart/signed/opaque signedData 仍按权威内层”“顶层 detached 签名（含文件名 smime.p7s 的 detached）走外层 HTML 且 `--fetch` 重取外层并重验签”“加密/opaque `--fetch` 绕过本地附件缓存重取（本地旧 p7m、服务端新 p7m；附件 Fetch 失败但外层缓存存在时绝不回退外层）且不发送外层 Type=2”“`--fetch` 在三种新模式下的刷新”。

#### 6.1.2 共享解析层（`html_doc.rs`，内部 AST）

- 输入：已取到的 HTML 字符串（普通邮件 `body_html`；S/MIME 邮件为解密/验签后内层 MIME 的 HTML part；纯文本邮件走文本路径）；输出内部 `DocAst`/`DocBlock`（**非**对外 wire 名称），纯函数、可单测。`--agent` 只把其子集序列化为 `eas-blocks-v1`（§6.1.4）；`--open` 不使用该 AST 渲染正文（使用净化后的原 HTML DOM），仅复用它的 cid/元数据/降级文本能力。
- 保留语义结构：段落、换行、有序/无序列表、引用层级、链接（文本 + URL）、强调（粗体/斜体/下划线/颜色摘要）、内嵌图片（`<img src="cid:...">` 与 `content_id` 对应、alt、文件名）、表格。
- 忽略/剥离非语义噪声：`<style>`、`class`/编辑器属性、`<script>`、注释、隐藏 preheader；仅在需要颜色/强调摘要与表头判定时读取**行内**样式，不解析外部/内嵌样式表（避免 CSS class 剥离与表头判定自相矛盾）。
- HTML 解析：使用 HTML5 DOM 解析器（`html5ever` 或等价，见 §3.2），UTF-8；不靠正则；缺失/畸形标签容错。
- 表格：按 `<tr>/<td>/<th>` 构造网格；`rowspan`/`colspan` 展开为矩形网格（合并单元格内容重复填到覆盖到的格，并在 table block 的 `spans` 中保留源单元格 `{row,col,rowspan,colspan}` 以便追溯归属）；单元格内 `<br>`/`<p>` 归一为空格，空白归一。
  - `spans` 坐标语义：`row`、`col` 均为 **0-based**，相对于最终输出的数据网格（`rows`，已剔除表头行），指向合并源单元格左上角；仅输出 `rowspan>1 || colspan>1` 且源单元格落在数据行内的 span；覆盖到的格重复填同一文本；表头行内的合并已展开到 `headers`，不列入 `spans`。span 超出表边界时按实际剩余行列截断；非法/0 的 span 按 1 处理；单个 span 值 > `MAX_SPAN` 时截断为 `MAX_SPAN` 并记录 warning。
  - **健壮性上限**：`MAX_TABLE_ROWS=2000`、`MAX_TABLE_COLS=200`、`MAX_TABLE_CELLS=100_000`、`MAX_SPAN=200`；单元格数按展开后的矩形网格 `rows * cols` 计；超过任一行/列/单元格上限时不建大网格，整表降级为顺序文本 blocks 并记录 warning（不得内存膨胀）。
  - 嵌套表格：`MAX_TABLE_NEST_DEPTH=3`（顶层表深度 0）；深度 ≤ 3 的嵌套表扁平化进外层单元格文本（按行拼接，行内单元格以空格连接，不生成嵌套 table block）；深度 > 3 或嵌套表自身超过上限时，该嵌套表按纯文本摊平进父单元格并记录 warning，外层表仍正常构建。
- 表头判定（确定性优先级，仅用 DOM 结构与行内样式）：`<thead>` → 首行全部 `<th>` → 首行所有单元格全部为 `<b>/<strong>` 包裹或行内 `font-weight:bold`，或首行单元格具有统一的行内 `background-color` → 判为 `headers`。仅由 class/`<style>` 定义的表头样式不参与判定；未命中则 `headers=[]`，首行也保留在 `rows` 中。若 `<thead>` 含多行，先按上述网格展开，再对每列把自上而下的非空单元格文本按序去重（相邻/完全相同只保留一次）后用 `" / "` 连接为单行 `headers`；其余数据行进入 `rows`。测试需覆盖 class 样式表头（预期 `headers=[]`）、多行 `<thead>`、空单元格、合并单元格、大跨度超限与嵌套表格（含深度超限）。
- 引用历史：识别常见引用容器/分隔（`-----原始邮件-----`、`blockquote`、Outlook/Coremail 引用块）并标记 `quoted: true`，便于 agent 区分新内容与旧上下文；无法可靠识别时保持原样不强行切分。
- 解析失败/空 HTML：回退现有 `html_text::html_to_text`；纯文本邮件生成单个段落/`code` 块，不丢正文。
- 文本归一：共享函数在进入渲染/序列化前清理文本中的 C0/C1 控制字符（仅保留 `\n`/`\t`），再由渲染器施加自己的 ANSI/JSON 转义。

#### 6.1.3 默认 human：终端富文本视图（`render/text.rs`）

- 输出顺序：邮件头（主题、From、To、Cc、时间、S/MIME 状态、附件摘要）→ 正文 → 附件/内嵌图片列表。
- 正文按 AST 渲染：段落换行、列表缩进、标题/强调用 ANSI（粗体/斜体/下划线/颜色/反显）近似；遵循 `NO_COLOR`（禁用全部 ANSI，仅用 ASCII/Unicode 结构符号）。链接显示为 `文本 (URL)`。
- **终端安全**：所有终端输出（主题、地址、正文、表格单元格、链接、附件名、warning）在施加渲染器自身 ANSI 之前，先经共享文本净化剥离 C0/C1 控制字符（保留正常换行/制表符）及 ESC/CSI/OSC 序列（复用/扩展现有 `sanitize_body_text` 思路）；`NO_COLOR` 只关闭自身样式，不能替代该净化；需有 OSC/CSI 注入测试。
- 表格按终端宽度对齐渲染（`unicode-width` 计算 CJK 双宽字符），首行表头可加粗；终端宽度未知/非 TTY 时按 100 列估算（`terminal_size` 或平台 API）。若表格超过可用宽度：依次尝试压缩列宽/换行；仍超宽则降级为逐行卡片（`行 N: 列名=值; ...`）并提示可 `--open` 查看原版排版。
- 内嵌图片显示占位 `[内嵌图片: 文件名]`（不取图、不联网）；普通附件列文件名与大小。
- 引用历史以分隔线与缩进展示（可选暗色）；纯文本邮件按段落/等宽换行显示；S/MIME 在头部显示解密/验签状态与 warning，内层正文按上述规则渲染。
- Fetch/降级按 §6.1.1；正文 Fetch 的认证/网络/协议错误沿用现有 `read` 行为转 warning 并 exit 0；凭据解析失败但存在本地正文/HTML/S/MIME 时降级 exit 0，否则沿现有认证错误码非零退出；S/MIME 解密/验签失败沿用现有行为：展示错误或 warning 并 exit 0（不当作正文失败）；正文缺失/截断输出末尾给 warning。

#### 6.1.4 `--agent`：给 agent 的结构化 JSON（`render/agent.rs`）

- 单独使用即输出 UTF-8 JSON（无需再给 `--json`；与 `--json`/`--html`/`--open` 互斥，用法错误退出 2）。输出稳定、确定排序、无 ANSI、无原始 HTML/CSS；错误仍走 stderr，stdout 不输出半截 JSON。字段新增遵守下方 `schema_version` 兼容规则。
- Schema v1 示例（示例数据均为合成占位，非真实邮件）：

```json
{
  "schema_version": 1,
  "id": 101,
  "folder": "Inbox",
  "server_id": "1:EXAMPLE",
  "subject": "示例主题",
  "from": {"name": "发件人示例", "address": "sender@example.com"},
  "to": [{"name": "收件人示例", "address": "recipient@example.com"}],
  "cc": [],
  "date": "2026-01-02T03:04:05Z",
  "body": {
    "format": "eas-blocks-v1",
    "blocks": [
      {"type": "paragraph", "text": "..."},
      {"type": "list", "ordered": true, "items": ["item 1", "item 2"], "quoted": true},
      {"type": "table", "headers": ["列 A", "列 B"], "rows": [["1", "2"], ["合并", "合并"]], "spans": [{"row": 1, "col": 0, "rowspan": 1, "colspan": 2}], "quoted": true},
      {"type": "image", "name": "image-1.jpg", "content_id": "cid-example-1", "alt": ""}
    ]
  },
  "links": [{"text": "示例链接", "url": "https://example.com/"}],
  "attachments": [
    {"id": 101, "name": "image-1.jpg", "size": 12345, "inline": true, "content_id": "cid-example-1", "source": "message", "index": null}
  ],
  "inline_images": [
    {"id": 101, "name": "image-1.jpg", "size": 12345, "inline": true, "content_id": "cid-example-1", "source": "message", "index": null}
  ],
  "smime": {"kind": "encrypted", "status": "decrypted_and_verified", "backend": "security_cms", "signer": {"subject": "CN=example", "issuer": "CN=EXAMPLE-CA", "email": "sender@example.com"}, "warning": null, "error": null},
  "warnings": [],
  "truncated": false
}
```

- `body.format` 固定为 `eas-blocks-v1`（§6.1.2 内部 `DocAst` 的对外子集）；`smime` 为**独立投影**（非直接复用旧 `SmimeResult`）：null 或 `{kind,status,backend,signer,error,warning}`，其中 `signer` 为 null 或 `{subject,issuer,email}`（与 `SmimeResult.signer` 的 `SignerInfo` 字段一致），错误/告警为 string 或 null，不包含 `body_text`（正文统一放 `body.blocks`）。`--json` 的 `smime` 仍保持旧 `SmimeResult` 原形（含 `body_text/warning/error` 等），互不影响。
- 字段来源与兜底：
  - `from` 从 `from_addr` 解析；`to`/`cc` 从 `to_addrs`/`cc_addrs` 逐项解析为 `{name,address}`（`name`/`address` 均为 string|null）。可解析时填解析结果；解析失败时 `name=null`、`address` 保留原始 trimmed 字符串；缺失时 `from={"name":null,"address":null}`、数组为空。
  - `date` 由 `received_at` 规范化为 RFC 3339 UTC 字符串（如 `2026-01-02T03:04:05Z`）；缺失或非法时为 `null`。
  - `folder` 为文件夹显示名（缺失回退 `folder_id` 字符串）；`id` 为本地 `message.id`；`server_id` 原样；`subject` 缺失用 `""`。
  - `attachments`：邮件自身附件与 S/MIME 内层附件统一使用对象 `{id: int|null, name: string, size: int, inline: bool, content_id: string|null, source: "message"|"smime_inner", index: int|null}`（见 §6.1.6）。`source:"message"` 时 `id` 为本地附件 id、`index:null`；`source:"smime_inner"` 时 `id:null`、`index` 为内层 MIME 遍历顺序 0-based；`name` 缺失时用 `attachment-<增量序号>` 兜底。`inline_images` 使用同一结构，仅包含正文实际引用到的 `inline:true` 项，按正文出现顺序去重（内容相同只保留首次引用）。
  - `schema_version` 兼容规则：当前 `schema_version:1`（`body.format:"eas-blocks-v1"`）。破坏性变更（删除/改名/改字段类型/改变字段语义/新增必填字段/改变排序语义）必须递增 `schema_version` 并同步把 `body.format` 升级为 `eas-blocks-vN`；仅新增可选字段或新增 block type 可在 v1 内追加，消费者必须忽略未知字段、跳过未知 block type（可在自身 warnings 提示）而不崩溃；已有字段含义不得改变。
- Blocks 类型：`paragraph`（`text`）、`list`（`ordered`、`items`）、`table`（`headers` 可为空数组、`rows` 二维字符串数组、`spans` 为可选合并源列表，坐标语义见 §6.1.2）、`image`（内嵌图片引用，不内联 base64）、`code`（等宽文本可选）。所有 block 可带 `quoted: true` 表示引用历史；不嵌套引用块；所有文本经共享净化（§6.1.2）后再序列化。
- 不输出原始 HTML、`<style>`、CSS 属性、编辑器 class；表格必须是真正的行列结构；`links` 去重保序；`warnings` 数组记录截断、HTML 缺失、Fetch 降级、内嵌图片未取到、验签失败等。
- 内容截断（`body_state=partial` 且 Fetch 失败）时 `truncated: true` 并在 `warnings` 说明；不编造内容。S/MIME 解密只得到纯文本时生成 paragraph blocks，并在 `warnings` 标注无 HTML 原文。
- `--json` 保留现有原始字段（`body_text`/`body_html`/`smime` 等）作为兼容接口；`--html --json` 继续走旧组合输出（§6 兼容矩阵），不破坏既有脚本/测试。

#### 6.1.5 `--open`：完整可视化邮件预览（`render/preview.rs`）

- 生成一个本地 HTML 阅读页并在系统浏览器打开，形态接近网页邮箱阅读页：
  - **头信息栏（受信任外壳）**：主题、From、To、Cc、时间、S/MIME 状态（明文/签名/加密 + 验签结果）、附件列表（文件名、大小、内嵌/普通标记）、warnings；所有头栏动态文本必须做 HTML 转义；头栏由 CLI 生成、不经正文 allowlist。头栏本地文件链接边界：普通 DB 附件一律 fail-closed 不生成链接；唯一例外是 CLI 将三重校验通过的内层光栅附件写入当前预览目录固定安全名 `attachment-<n>.<ext>` 后生成的链接；绝不接受邮件提供的文件名、路径或 URL。
  - **正文区**：**净化后的原 HTML DOM**（保留原排版/样式/表格/颜色；不是 `html_doc` 的 AST），纯文本邮件用严格转义的 `<pre>` 等宽显示，写入独立文件 `body.html`。
  - **内嵌图片**：把正文引用的 `cid:` 内嵌附件取回（本地 `local_path` 优先，否则幂等 ItemOperations Fetch）。普通邮件的 DB `Attachment` 没有 MIME 字段，因此**仅依据文件头魔数**识别 PNG/JPEG/GIF/WebP，并用验证后的魔数决定 `data:image/(png|jpeg|gif|webp);base64,...` 内嵌 URI；S/MIME 内层 CID 图片还需魔数与 `InnerPart.mime` 一致。无法识别、SVG 或非光栅类型不内嵌，显示占位并记 warning；不写 `file:` 路径。仅 `--open` 实际取图/内嵌时适用上限：`MAX_INLINE_IMAGE_COUNT=100`（按正文中去重后的唯一 CID 数计，重复引用同一 CID 不重复计数且只内嵌一次）、`MAX_INLINE_IMAGE_BYTES=10 MiB`（单张解码后的原始图片字节）、`MAX_INLINE_IMAGE_TOTAL_BYTES=50 MiB`（去重后原始图片字节累计，不是 base64 编码后的 `body.html` 大小）。按正文首次出现顺序处理；附件元数据估算超限时不 Fetch/不内嵌；元数据缺失或被低估时允许先 Fetch，随后按实际字节拒绝内嵌；超限位置显示占位并在头栏/警告记 warning。
  - **普通（非内嵌）附件与 S/MIME 内层附件**：普通（非内嵌）附件只列清单，不自动下载全部内容；给出 `eas-cli download --id <message_id> <attach-id>` 提示（带 `--id` 避免 seq 漂移）。当前 DB attachment 表与 `Attachment` 模型没有 MIME 字段（`parse_attachment` 也未解析 `ContentType`），且 P15 不新增 SQLite schema，因此普通（非内嵌）附件一律 fail-closed：即使本地已缓存也不生成头栏 `a href`，只保留原缓存路径、显示文件名/大小与下载提示，不复制为 `.bin`。S/MIME 内层附件有 `InnerPart.mime`：仅当 `InnerPart.mime`、规范化扩展名与文件头魔数三者一致且属于 `PREVIEW_OPENABLE_EXTS={png,jpg,jpeg,gif,webp}` 光栅类型时，写入 `attachment-<n>.<ext>` 并在头栏提供 `file://` 链接；否则写入 `attachment-<n>.bin` 且不生成 `a href`，只显示文件名/大小与所在预览目录（后续若为 schema 增加 `content_type`，才可按同样规则启用普通附件链接）。HTML/XHTML/SVG/XML/JS/宏文档/PDF 等主动内容类型一律不可点击；声明与内容不符的伪装文件同样不入白名单。离线测试覆盖普通（非内嵌）附件全部无 `a href` 且不产生 `.bin`，以及内层伪装 `.txt` 实为 HTML、扩展名/MIME/魔数不一致、PDF/SVG/JS/宏文档及主动内容附件均无 `a href` 且落盘 `.bin`；普通 CID 图片按魔数识别、内层 CID 魔数与 MIME 不一致时占位 warning。
- **正文净化（allowlist，基于 DOM 解析器，不用 blocklist/正则）**：
  - 仅允许安全标签白名单（结构/排版/表格/链接/图片/列表/引用/`style` 等）；剥离 `script`、`iframe`、`frame`、`object`、`embed`、`form`/输入控件、`base`、`meta`（含 http-equiv=refresh）、`link`、`svg`、`math`、`template`、`noscript` 等危险/外部加载标签及未知标签（可保留其安全文本）；
  - 仅允许安全属性白名单（`style`、`href`、`src`、`alt`、`title`、`width`、`height`、`colspan`、`rowspan`、`dir`、`lang`、`class` 等，另允许 `img` 上的 `data-eas-remote-src`）；剥离所有 `on*` 事件、`srcdoc`、`srcset`、`formaction`、`ping`、`background` 及 `javascript:`/`vbscript:` 等危险 URL；原始 HTML 自带的 `data:` URL（含 `data:image/*`、`data:text/html`）在净化阶段一律剥离，不信任邮件直接提供的 data URI（仅保留 `cid:` 占位，随后由 CLI 对魔数校验通过且未超上限的 CID 图片写回 `data:image/...`；因此最终 `body.html` 中出现的 `data:image/*` 只能来自 CLI 重写）；`a href` 仅允许 `http`/`https`/`mailto` 并加 `rel="noopener noreferrer"`；`img src` 仅允许 CLI 重写生成的 `data:image/(png|jpeg|gif|webp)`（远程 https 图片经 `--allow-remote` 单独恢复），禁止任意 `file:` 路径（正文中不出现任何本地文件链接）；`data-eas-remote-src` 仅净化器可写入、仅允许出现在 `img` 上、值经 HTML 转义且永不加载/不参与 CSP 放行；
  - CSS 净化：解析内联 `style` 与 `<style>` 文本，仅保留安全声明属性白名单（字体、颜色、背景色、文本、边框、间距、宽高、对齐、display/vertical-align 等），拒绝/丢弃 `@import`、`url()`（含 `image-set()`）、`expression()`/`behavior`、`javascript:` 及无法解析的声明；检查前先规范化 CSS 转义/注释，防绕过；解析失败丢弃该声明/样式块；
  - **页面结构与 CSP**：预览目录包含 `index.html`（外壳）与 `body.html`（净化正文）。外壳用 `<iframe id="mail-body" sandbox="" src="body.html" title="邮件正文">` 隔离正文（`sandbox` 不带任何 `allow-*`：无脚本、无同源、无弹窗/顶层导航；正文内链接保留 `href` 但点击不会离开预览页，可由用户复制 URL）；外壳 `<meta http-equiv="Content-Security-Policy">` 为 `default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; connect-src 'none'; frame-src file:`（`frame-src file:` 只允许加载同预览目录的本地 `body.html`，外壳不加载任何远程资源）；`body.html` 自带 `<meta http-equiv="Content-Security-Policy">`：`default-src 'none'; img-src data:; style-src 'unsafe-inline'; script-src 'none'; base-uri 'none'; form-action 'none'; object-src 'none'; connect-src 'none'; frame-src 'none'`（`frame-src 'none'` 阻止正文嵌套任何子 frame，净化器同时剥离 `iframe`/`frame`；`--allow-remote` 时仅 `body.html` 的 `img-src` 改为 `data: https:`）。外壳不加载邮件原始 HTML，正文无法读取外壳 DOM 或执行脚本；离线测试静态校验两份文件/CSP/iframe 属性，真实浏览器验收在 macOS Safari + Chrome、Windows Edge 中确认正文正常显示且嵌套 iframe/脚本被阻止。
- **远程资源**：默认阻止远程图片/外部 CSS/字体（防跟踪像素与隐私泄露）：净化时把远程图片 URL 存为 `data-eas-remote-src` 占位、不写 `src`，头栏提示被阻止数量（`data-eas-remote-src` 仅净化器可写入、仅允许出现在 `img` 上、值经 HTML 转义且永不加载）；显式 `--open --allow-remote` 仅放行 **HTTPS** 远程图片（仍禁脚本、禁外部 CSS/字体/`file:`），同步把 `body.html` CSP 调整为 `img-src data: https:`。`--allow-remote` 仅与 `--open` 同用。
- **预览文件管理**：
  - 根路径 `<数据目录>/preview/<account_hash>/`；最终目录 `<message_id>-<server_id_hash>/`；构建临时目录 `.tmp-<message_id>-<server_id_hash>-<pid>-<nonce>/`；替换备份 `.old-<message_id>-<server_id_hash>-<nonce>/`；锁文件 `<数据目录>/preview/<account_hash>/.locks/<message_id>-<server_id_hash>.lock`（持久零字节文件，Unix 0600 / Windows 受保护 DACL；启动清理不删除锁文件，避免 unlink/recreate 竞态；`account_hash`/`server_id_hash` 为稳定哈希，避免跨账号/ID 复用冲突）。最终目录含 marker `.eas-cli-preview.json`（`version`、`tool:"eas-cli-preview"`、`account_hash`、`folder_id`、`message_id`、`server_id`、`server_id_hash`、`created_at`）、`index.html`、`body.html` 与 S/MIME 内层附件安全文件（`attachment-<n>.<ext>`，仅校验通过的光栅类型用扩展名，其他 `.bin`）；marker 最后写入并在替换前校验字段与目录名一致。
  - Unix 0700 目录 / 0600 文件；Windows 用 `secure_fs` 受保护 DACL 并拒绝 symlink/junction/reparse point；持锁后在同级临时目录构建；**替换协议**：若最终目录存在，先 rename 为 `.old-*` → rename 临时目录为最终目录 → 删除 `.old-*`；若第二次 rename 失败则把 `.old-*` 还原为最终目录、删除临时目录并保留旧预览；若还原也失败，留待下次启动按 `.old-*` 规则恢复。备份 `.old-*` 恢复前必须校验其 marker 的 `tool/account_hash/message_id/server_id_hash` 与 `.old` 目录名及父 `account_hash` 一致；marker 无效/不匹配的 `.old-*` 不恢复也不删除。
  - **锁与崩溃恢复**：使用 OS 级排他文件锁（Rust std `File::try_lock`，Unix flock / Windows LockFileEx；无需新增 crate），进程崩溃或退出时由内核自动释放，不存在陈旧锁或基于删除/owner token 的 TOCTOU 竞态。获取：open/create 锁文件后 `try_lock`；失败时每 100ms 轮询最多 `PREVIEW_LOCK_TIMEOUT_SECS=30`，超时报错（exit 1）且不破坏已有最终目录。建临时目录、替换、回滚及启动清理的条目操作都必须在持有对应 key 排他锁时进行；启动清理对候选 `.tmp`/`.old`/超期最终目录先 `try_lock`，拿不到（有活动进程）跳过；拿到后在锁内重新校验条目存在与名称格式再操作。`--open` 启动清理只作用于 `<数据目录>/preview/<account_hash>/` 下本工具命名格式的条目：取得对应 key 排他锁后，在锁内复核并删除 `.tmp-*`；`.old-*` 在最终目录缺失且 marker 校验一致时恢复为最终目录，最终已存在且 marker 校验一致则在锁内删除；无法占锁或 marker 无效的条目跳过。
  - 保留期固定常量 `PREVIEW_RETENTION_DAYS=7`；同封重开替换旧目录；启动清理仅删除持锁且 marker 校验通过（工具标识、account_hash、message_id/server_id_hash 与目录名一致）且 `created_at` 超过保留期的最终目录，marker 无效/不匹配的目录不碰；不碰其它目录/文件；不把解密明文/预览内容写回 SQLite。
- **浏览器启动与输出**：macOS `open <file>`；Windows `ShellExecuteW`（`windows-sys` 增补 `Win32_UI_Shell`）；Linux 尝试 `xdg-open`（best-effort、不在 P15 验收范围）。启动失败仍输出 `preview: <index.html 的绝对路径>` + warning，退出码 0；启动成功输出 `opened: <index.html 的绝对路径>`。为脚本提供 `--open --print-path`：生成预览但不启动浏览器，stdout 仅输出一行 `index.html` 的绝对路径（无其它装饰，便于稳定解析）；测试通过可注入 launcher 断言路径/内容，不实际拉起浏览器。
- **降级与退出码**：无 HTML 的纯文本邮件生成 `<pre>` 页面；S/MIME 解密/验签失败沿用现有 `read` 行为（展示错误/warning 且 exit 0，不崩溃）；单个内嵌图片取回失败在该位置占位并在头栏 warning，页面仍生成（exit 0）；正文 Fetch 的认证/网络/协议错误沿用现有 `read` 行为转 warning 并 exit 0（页面按可用本地正文生成，见 §6.1.1）；凭据解析失败但存在本地正文/HTML/S/MIME 时降级 exit 0，否则沿现有认证错误码非零退出。
- `--html` 保持现有语义（输出头 + 原始 HTML 内容/片段），不是完整可浏览文档；`--html --json` 保持旧 JSON 兼容；需要“像邮箱一样看效果”统一用 `--open`。

#### 6.1.6 S/MIME 内层 MIME 解析（前置扩展，`smime.rs`）

- **数据模型**：解密（enveloped-data）与验签（signed-data / 内层 signed）成功后返回内层结构 `InnerMime { html: Option<String>, text: Option<String>, inline_parts: Vec<InnerPart>, attachments: Vec<InnerPart>, warnings: Vec<String> }`；`InnerPart { content_id: Option<String>, filename: Option<String>, mime: String, size: usize, data: Vec<u8> }`（`InnerPart.data` 始终在内存持有，随命令结束释放；总量受下方 `MAX_MIME_TOTAL_BYTES=64 MiB` 限制；不落临时文件）。`SmimeResult` 内部扩展该结构；对外 `--json` 旧字段（`kind/status/backend/signer/body_text/warning/error`）保持不变，不把 `InnerPart.data` 序列化进 JSON。
- **正文选择规则**：
  - 以解密/验签后的内层 MIME 为权威来源，沿用 §8.1 不回退外层缓存正文/HTML 的规则；
  - MIME 树递归遍历（复用现有 `MAX_MIME_DEPTH=16`，新增 `MAX_MIME_PARTS=1000` 与 `MAX_MIME_TOTAL_BYTES=64 MiB`；超限时停止继续收集、保留已得结果并写 `InnerMime.warnings`，不无限累积内存）：
    - 叶子：`text/html` → `html`（首个非空）；`text/plain` → `text`（首个非空）；`image/*` 或带 `Content-ID` 的叶子、以及 `Content-Disposition: inline` 的叶子 → `inline_parts`；其余叶子 → `attachments`；`filename` 缺失时留 `None`。
    - `multipart/alternative`：递归处理全部子 part；`html` 取首个非空 HTML（通常来自 related 分支），`text` 取首个非空纯文本；`inline_parts`/`attachments` 合并各分支并按 `(content_id, size, filename)` 去重；旧 `body_text` 继续保持现有 plain 优先逻辑。
    - `multipart/related`：根 part 为 `start` 参数指定的 Content-ID（去尖括号/空白、ASCII 大小写不敏感）否则第一个子 part；递归根 part 得到正文；其余带 `Content-ID` 的 part 归 `inline_parts`；无 `Content-ID` 的 part（无论 disposition，非 CID 资源）归 `attachments`。
    - `multipart/mixed`：按顺序找第一个能产生正文（HTML 或文本）的子 part 作为正文容器递归；其余子 part 按叶子规则归类（inline 图 → `inline_parts`，其余 → `attachments`）；正文容器之后出现的第二份 HTML/文本按附件处理并记 warning。
    - `multipart/signed`：沿用验签后对签名的内层 MIME 递归；内层 opaque signedData（`application/pkcs7-mime; smime-type=signed-data`）解出 eContent 后递归；`enveloped-data` 解密后递归；位于解密/验签后内层 MIME 时均视为权威内层正文，不回退外层，也不按顶层 detached 处理。
    - 嵌套 `alternative(plain, related(html, cid))` 由上述递归覆盖：HTML 与 CID 图片来自 related 分支、纯文本来自 plain 分支、CID 图片进入 `inline_parts`。
  - 只有纯文本时 `html=None`，human/agent/open 走纯文本路径并标注无 HTML 原文；只有 HTML 时 `text=None`；
  - CID 匹配：`Content-ID` 与 `cid:` 引用均去掉尖括号与首尾空白后精确匹配；未命中时做一次 ASCII 大小写不敏感匹配；仍未命中则显示占位 + warning。文件名先做安全清理，预览落盘使用内部安全名（§6.1.5）。
- **内层附件与输出**：
  - `read --agent` 把它们列入 `attachments`（`source:"smime_inner", id:null, index:<0-based>`，字段见 §6.1.4）与 `inline_images`（正文引用到的）；不新增数据库行、不分配 DB attachment id；
  - `read --open` 把内层附件（含普通附件与内嵌图片）写入预览目录的内部安全文件名并在头栏列出；仅校验通过的光栅类型（`InnerPart.mime`+扩展名+魔数一致）提供可点击链接，其余只显示文件名/大小/目录位置（不生成 `a href`，详见 §6.1.5）；`download` 子命令本阶段不扩展寻址内层附件（它们不在 DB，文档说明可通过 `--open` 预览目录获取）；
  - 既有 `--html` / `--json` 行为保持兼容：`--html` 对加密邮件继续沿用现有“跳过外层 body fetch + S/MIME 提示/不输出外层 HTML”的语义（不因 P15 改成解密 HTML），`--json` 的 `smime` 结构不变；P15 新模式（默认 human/`--agent`/`--open`）使用 `InnerMime`。
- **生命周期与安全**：`InnerPart.data`/`InnerMime` 仅在内存存活于命令执行期间，结束即释放，不落临时文件；不把解密明文写回 SQLite/日志；预览页只写入用户显式 `--open` 的预览目录并按 §6.1.5 生命周期清理；错误信息仍脱敏。
- **测试**：合成样本覆盖加密含 HTML+CID 图片+普通附件、纯文本加密、signed inner、验签失败但正文可读、`alternative(plain, related(html, cid))` 嵌套树、related 无 CID 附件、mixed 多正文、part/字节上限、CID 大小写/未命中、`--json`/`--html` 旧兼容、`--agent`/`--open` 新路径。

---

## 7. MIME 构建（发信）

- 用 `mail-builder`：
  - headers：From = 账号邮箱；To/Cc/Bcc 逗号分隔；Subject（库做 RFC 2047 编码）；Date（RFC 2822）；Message-ID（`<uuid@domain>`）；MIME-Version
  - body：`text/plain; charset=utf-8` 或 `text/html`；`--html` 时 content-type 换 html
  - Bcc：EAS raw SendMail 没有独立信封参数，`Bcc` 头必须写入提交给服务器的 raw MIME（否则服务器无法路由 Bcc 收件人）；CLI 的 dry-run/JSON/human 输出不展示 Bcc 地址（只显示数量），避免本地泄露
- 附件：`multipart/mixed`，每段 `Content-Disposition: attachment; filename=...`，base64
  - 统一 CRLF
- 12.0 SendMail 不需要 WBXML 包装（spike 已验证 raw message/rfc822 200）
- 发送后本地不做 opimistic 插入；等下次 `sync` 在 Inbox/已发送里看到

## 8. S/MIME（P8）

### 8.1 收信：检测与解密 / 验签

- **检测**：Sync 到的附件里有 `smime.p7m`（通常为 enveloped-data 加密）或 `smime.p7s`（签名附件；CMS 结构可能为 opaque signedData（内含 eContent）或 detached 签名，**文件名不决定分类**），且 `Body.EstimatedDataSize=0` → 记 `smime='encrypted'/'signed'`
- **解密路径**：macOS 自带 `security cms -D -i <file>` 可对 PKCS7 做解密/验签（自动使用登录钥匙串里的 S/MIME 身份，可能弹一次钥匙串访问授权）
  - 实现先用子进程调 `security cms -D -i`（零新依赖），解析输出 MIME，再把解出的正文覆盖显示
  - 如需更可控，再换 `Security.framework`（`objc2-security` / `security-framework` CMSDecoder）
- **验证样例**：spike 里 `sync_items` 的 `1:1:1tbiEXAMPLEID`（Subject `<redacted-subject>`）附件 `smime.p7m`（FileReference `1:1tbiEXAMPLEID:1`，39498 bytes）
- **钥匙串**：`security find-identity -v -p smime` 已有 2 个有效身份
- **P8a 实现**（已完成）：`src/smime.rs` 负责检测、DER/MIME 嗅探、MIME 解码、`CommandRunner` 子进程封装（超时/错误脱敏）、openssl pfx 与 `security cms` 后端；`src/service/smime.rs` 负责附件取字节（本地 `local_path` 优先，否则 ItemOperations 幂等 Fetch）、0700/0600 临时文件清理，且**不把解密明文写回 DB**；`read` 自动解密展示，`smime show <id>` 聚焦输出；`--json` 的 `smime` 字段为结构化结果（`kind/status/backend/signer/body_text/warning/error`）。签名附件优先识别 opaque attached `signed-data`（`smime.p7s` 内嵌 eContent，支持 BER 不定长 ContentInfo）：即使服务器同时提供了外部 `Body` 文本，也以内嵌 eContent 为准验签并提取正文；内嵌正文为空或仅附件时不回退展示外层缓存正文/`read --html` 缓存 HTML；仅当附件是 detached 签名时才用外部候选正文验签，缺少原始签名 MIME 实体时通常得到 `verification_failed`，但会展示正文与签名者证书摘要（不冒充 valid）。解密成功后的内层载荷（普通 MIME、multipart/signed 或内层 opaque signedData，即使正文为空/仅附件）同样作为权威正文来源，不回退外层缓存正文/HTML。P15 新模式路由矩阵见 §6.1.1：按 CMS 结构与所在 MIME 层级分类（顶层 opaque signedData 与解密后内层 signed 均用权威内层且不取外层 Type=2；仅无 eContent 的顶层 detached 用外层正文并展示验签结果）；`smime.p7s` 只是容器名，不能作为 detached 判据。
- **真实钥匙串联调（2026-12-22 已完成）**：正常 HOME 且用户授权钥匙串时，`security cms -D` 成功解密真实 `smime.p7m`；`read`/`smime show` 对抽查的 7 封真实加密邮件均 exit 0，内层 signedData 得到 `decrypted_and_verified` 并提取签名者摘要；普通加密 MIME 得到 `decrypted`。最大件（13.5MB）约 17.9s 完成。联调中发现并修复无 `ca_file` 时 warning 重复拼接问题（`InspectedPayload.warning` 只保留 payload 解析级 warning，验签 warning 仅由 `verify.warning` 持有，`9d686e5`）。
- **P15 扩展（设计，待实现）**：解密/验签结果新增内层 MIME 结构 `InnerMime`（HTML part、内嵌 CID 附件、普通附件及字节），供 `read` 双模式与 `--open` 使用（模型/选择规则/生命周期详见 §6.1.6）；当前实现仅保留纯文本 `body_text`，是加密邮件无法按原排版展示的缺口。不回退外层缓存正文/HTML 的既有规则不变；不把解密明文写回 DB；`--json`/`--html` 旧行为与字段保持兼容。

### 8.2 发信：签名 + 加密 —— 收件人公钥从哪来

**主路径（已实测，spike6.py）：EAS `ResolveRecipients` + `CertificateRetrieval`**，直接从公司 GAL 取每个收件人的 X.509 证书。

请求（ResolveRecipients codepage = 10）：
```xml
<ResolveRecipients xmlns="ResolveRecipients">
  <To>user@example.com</To>          <!-- 每个收件人一个独立的 To 元素！ -->
  <To>user@example.com</To>
  <Options>
    <CertificateRetrieval>1</CertificateRetrieval>   <!-- 1 或 2 实测返回相同 -->
    <MaxCertificates>5</MaxCertificates>
  </Options>
</ResolveRecipients>
```
响应：
```
ResolveRecipients.Status = 1
Response.To / Response.Status
  Recipient { Type, DisplayName, EmailAddress,
              Certificates { Status, CertificateCount,
                             Certificate (Base64 DER，可能多张) } }
```

实测结果（2026-12-22）：
- `alice@example.com` → 1 张，约 1.96 KB DER，`CN=张三, emailAddress=alice@example.com`，issuer `EXAMPLE-CA`，2025-04-30 ~ 2030-04-29
- `bob@example.com`、`carol@example.com` → 各 1 张，2026-10 ~ 2031
- 三张证书都带 **EKU: E-mail Protection**、**KeyUsage: Digital Signature, Key Encipherment**（可直接用于 S/MIME 加密）
- 外部地址 `test@example.com` → Response 里**没有它的条目**（视为「无证书」）
- **坑**：把多个地址塞进同一个 `<To>` 字符串时服务器只返回 `Status=1` 而没有任何 Response；必须每个地址一个 `<To>` 元素

**证书查找与校验流程（发信时）**：
1. 归一化全部收件人：To + Cc + Bcc，**外加发件人自己**（否则已发送副本解不开）
2. 查本地 `cert_cache`（§5.1）→ 命中且有效直接使用
3. 未命中 → 一次 `ResolveRecipients`（所有未知地址各一个 `<To>`，`CertificateRetrieval=1`、`MaxCertificates=5`）→ 写入 `cert_cache`（`source='gal'`）
4. 仍缺证书的地址 → **报错并列出缺证书的收件人**，由用户决定（换人 / 去掉 / 显式明文发），**不静默降级明文**
5. 校验每张证书：有效期内（notBefore ≤ now < notAfter）、EKU 含 `emailProtection`、KeyUsage 允许加密（RSA: `keyEncipherment`；ECDH: `keyAgreement`）、证书里的 email（subject emailAddress 或 SAN rfc822Name）与地址一致；同一地址多张取最合适/最新的
6. 兜底来源（缓存/手动）：
   - 从已收到的 S/MIME **签名**邮件（`smime.p7s` / `multipart/signed`）的 PKCS7 里提取签名者证书 → `cert_cache(source='signed_mail')`
   - 手动导入 `.cer`/`.pem`（`cert_cache(source='manual')`）
   - 自己的证书：从钥匙串 S/MIME 身份取（`security find-identity -v -p smime`）

**签名 + 加密的组装（sign-then-encrypt）**：
1. 按 §7 构造 MIME（正文/附件）
2. 签名（二选一，取决于私钥来源）：
   - **PKCS#12 / PEM 私钥（推荐，非交互、不弹钥匙串）**：`openssl cms -sign -binary -nodetach -md sha256 -in content.eml -signer signer.pem -inkey key.pem [-certfile ca.pem] -outform DER -out signed.p7s`
     - 本机可用文件：`~/path/to/identity.pfx`（含证书链 + 私钥，SHA-1 `XXXX...` = 钥匙串身份 `<keychain-identity>`，`CN=张三, emailAddress=alice@example.com`，2025-04-30~2030-04-29）。用 `openssl pkcs12 -passin env:<VAR>` 提取到 0600 临时文件。
   - **钥匙串身份**：`security cms -S -N "<identity>" -G -P -H SHA256 -i content.eml -o signed`（`-N` 传邮箱地址可匹配；每次访问私钥会弹 Keychain 授权框，锁屏/无人时卡住——自动化不适合）
3. 加密：`openssl cms -encrypt -binary -outform DER -aes128 -in signed.p7s -out msg.p7m -recip cert1.pem -recip cert2.pem`（每个收件人一个 `-recip`，只需公开证书，不碰私钥）。算法用 AES-128-CBC（RFC 5751 必选，兼容老客户端；可配 AES-256）
   - 备注：`security cms -E -r <id>` 只按钥匙串里的证书/昵称找收件人，所以加密这步用 openssl + PEM 更顺手
4. 外层 MIME：`Content-Type: application/pkcs7-mime; smime-type=enveloped-data; name="smime.p7m"` + `Content-Transfer-Encoding: base64`（+ `Content-Disposition: attachment; filename="smime.p7m"`）
5. 作为 SendMail 的 raw MIME body 发出（与普通发信完全相同）
6. Bcc：作为 CMS recipient 参与加密；EAS raw SendMail 无信封参数，因此外层提交给服务器的 MIME 仍需带 `Bcc` 头供服务器路由（服务器投递时按常规剥离）；CLI 输出不展示 Bcc 地址
7. 只签名不加密时：实现使用 opaque attached `application/pkcs7-mime; smime-type=signed-data`（`smime.p7s`，内嵌 eContent；亦兼容 `multipart/signed` detached 验签）

实测结果（2026-12-22，`<local-spike-dir>/spike7b.py`）：
- 发给 `alice@example.com` + `bob@example.com`，两位收件人证书均从 GAL 拿到（后者为 2026-11-28~2031-11-27 新证书，OU 示例公司）
- SendMail → HTTP 200 空响应；Inbox 3 个月窗口同步翻到该信（serverId `1:1:1tbiEXAMPLEID`），表现为 `smime.p7m` 附件（EstimatedDataSize 5049B）、`Body.EstimatedDataSize=0`（与线上收到的加密邮件一致）
- `ItemOperations` 按 FileReference 取回附件 = 发送的 `msg.p7m` 逐字节相同；用自备私钥 `openssl cms -decrypt` → 解出的 signedData 与签名产物逐字节相同
- `openssl cms -verify -noverify` 通过且内容 = 原始 MIME；`openssl cms -verify -CAfile chain.pem -purpose smimesign` 也通过（pfx 里带 EXAMPLE-CA 链）
- CMS 两收件人 serial 与两张 GAL 证书一致；`security cms -S` 因锁屏无法点 Keychain 授权框而挂起，故用 pfx 私钥走 openssl
- 待确认：bob 那端用其客户端实际解密打开（本地无其新证书对应私钥——钥匙串里的 XXXX... 是 2023 老证书）

**CLI（后续）**：
```
eas-cli send ... --sign --encrypt       # 默认读 config [smime] default_mode
eas-cli certs <email>...                # 查/刷新收件人证书（打印 subject/issuer/有效期）
```

---

- **P8b 实现**（已完成）：`src/eas/resolve.rs`（page 10 请求/响应）；`src/service/certs.rs` + `src/store/cert_cache.rs`（证书校验、选择最新有效、缓存优先→GAL→自身 pfx 兜底、`certs` 命令）；`src/smime.rs` + `src/service/send.rs` + `src/mime.rs`（pfx 提取→sign→encrypt，sign-only/encrypt-only/sign-then-encrypt，外层 `application/pkcs7-mime`，用户可见输出不泄露 Bcc；任一收件人缺有效证书则失败不发送）；`[smime] default_mode` 与 CLI `--sign/--encrypt/--pfx/--pfx-pass-stdin`。
- **真实公司 pfx 联调（2026-12-22 已完成）**：`eas-cli send --sign --encrypt --pfx ~/path/to/identity.pfx --pfx-pass-stdin` 从本人发给本人成功；同步回取 `smime.p7m` 后经钥匙串 `security cms -D` + 内层 `openssl cms -verify` 得到 `decrypted_and_verified`（签名者 `CN=张三, emailAddress=alice@example.com`，issuer EXAMPLE-CA），解密正文与发送内容一致（CRLF 归一化）；另用从 pfx 提取的 EXAMPLE-CA 公共证书作临时 `ca_file` 重跑，证书链校验通过且无 warning。测试信已永久删除；pfx 密码仅经 stdin 传入子进程，临时 CA/config/输出已清理。Apple Mail GUI 打开未单独执行。

### 8.3 Windows 原生证书库（P10c 已实现）

- **后端选择**：`[smime] pfx_path` / `--pfx` 配置时仍优先 openssl（跨平台不变）；未配置时 macOS 用 `security cms`，Windows 用原生证书库（`SmimeBackend::WindowsStore`）。
- **证书库**：默认只打开 `CurrentUser\My`（只读）；找不到身份时报错并提示用 `[smime] cert_thumbprint` 指定。
- **身份选择**：有私钥、当前有效（NotBefore ≤ now ≤ NotAfter）、EKU 含 emailProtection（或无 EKU）、SAN `rfc822Name` 或 Subject email 匹配当前账号邮箱；多个匹配取 NotAfter 最新，仍不唯一则报错要求配置 `cert_thumbprint`。
- **收信**：
  - 解密：`CryptDecryptMessage`（`CRYPT_DECRYPT_MESSAGE_PARA` 引用系统证书库）
  - 验签：opaque `CryptVerifyMessageSignature`、detached `CryptVerifyDetachedMessageSignature`；要求 CMS 中恰好 1 个签名者（多签名者报错）；签名者 Subject/Issuer 从 `CMSG_SIGNER_INFO_PARAM` + 证书查询取得，不依赖 openssl
  - 证书链：配置 `ca_file` 时校验链，要求 leaf 不带 EKU 或 EKU 含 `emailProtection`（RFC 5280 语义；`RequestedUsage` + 显式检查，带其他 EKU 而无 `emailProtection` 拒绝），禁用 AIA/在线证书获取（`CERT_CHAIN_DISABLE_AIA` + `CERT_CHAIN_CACHE_ONLY_URL_RETRIEVAL` + `CERT_CHAIN_DISABLE_AUTH_ROOT_AUTO_UPDATE`）；`ca_file` 中必须至少有一张「自签签名有效且 BasicConstraints CA:TRUE」的证书，这些证书作为排他根，非自签/非 CA 证书与 CMS 内嵌的证书放入附加 store（内嵌证书与非根证书不能成为信任根）；未配置 `ca_file` 时沿用「仅验签名 + 标注未校验证书链」语义
- **发信**：
  - 签名：`CryptSignMessage`（SHA-256，opaque attached，与现有格式一致），并将系统链中的非根中间证书嵌入 CMS；签名链构建失败或链状态异常（如缺中间证书/不可信根）时报错，不降级产出缺链 CMS，且禁止自动更新根证书
  - 加密：`CryptEncryptMessage`（AES-128-CBC `szOID_NIST_AES128_CBC`，收件人证书沿用 `cert_cache`/GAL）
  - 私钥只通过系统 store/CNG 使用，不导出、不落临时文件；可能触发智能卡/PIN 系统弹窗，需在文档说明
- **分平台抽象**：证书选择、错误映射、pipeline 衔接通过 trait 封装以便离线 mock 单测；CryptoAPI 调用保持薄封装；不提交任何测试证书/私钥（Windows CI 运行时生成临时证书并清理）。
- **实现/验证（2026-12-22）**：`src/smime_windows.rs` 已实现上述后端与 `cert_thumbprint` 消歧；Windows 真机验证了原生加密、attached/detached 验签、`ca_file` 链校验、`CurrentUser\My` 身份查找错误映射及配置/状态 JSON 的 `backend` 字段。交互式桌面会话中完成私钥导入与真实联网端到端：`send --sign`/`--encrypt`/`--sign --encrypt` 自发自收回取分别为 `verified`/`decrypted`/`decrypted_and_verified`（`backend = windows_store`，无 warning，正文与主题一致）；仅签名 opaque `smime.p7s` 无外部 `body_text` 时按 signedData 内嵌 eContent 显式验签并提取正文（详见 PLAN 10c 验收记录）。

---

## 9. 安全与运维

- 日志：默认只写 stderr；`RUST_LOG=debug` 可开调试，但**所有请求头（Authorization）与密码字段脱敏**
- 本地 DB 与附件目录权限：Unix 0600/0700；Windows 临时私密文件/目录在创建时通过 `SECURITY_ATTRIBUTES` 直接应用受保护 DACL（当前用户、SYSTEM、Administrators；目录 ACE 带 OI/CI 继承）并以句柄级 `SetSecurityInfo` 再次收紧，避免先创建后按路径收紧的 TOCTOU；对已存在文件收紧权限时通过句柄属性确认目标是普通文件/真实目录并拒绝 symlink/junction/reparse point/device；附件目录（含显式 `-o` 父目录，相对路径先基于当前工作目录展开）逐级检查当前目录、祖先与目标目录拒绝 junction/reparse point；不加密（用户目录内）
- 网络：只访问配置的 server；不验证 SSL 跳过（`--insecure` 不提供）
- 频率：同步串行请求，服务器响应 ~0.2s；翻页时 每页之间无额外 sleep（必要时 50–100ms）
- 凭据：见 §5.3

## 10. 风险与未验证项

| 风险/未知 | 影响 | 应对 |
|---|---|---|
| HTML-only 邮件：`BodyPreference Type=1` 可能返回空正文（实测已验证） | 读信显示空白 | **已解决（2026-12-22）**：`read` 默认在纯文本缺失/为空时 Fetch `BodyPreference Type=2`（HTML），缓存到 `body_html` 并用 `html_text::html_to_text` 转成可读文本写回 `body_text`；`read --html` 输出原始 HTML；真实服务器实测 Type=2 可用 |
| `SaveInSentItems=1`（12.0 查询参数）是否真的把信存进已发送 | 已发件箱缺副本 | **已验证：2026-12-22 实测不生效**（query 参数在尾/首、值 `1`/`true` 均无效，`sync -f 已发送` 看不到发出的信）；发信仍带该参数以兼容其它服务器，文档注明本服务器上已发送副本缺失 |
| Sync 状态机在中断/网络抖动下的幂等性 | 重复/丢信 | 先落库 key；按 ServerId upsert；重跑安全 |
| Sync `Status` 错误码具体含义 | 错误提示不精确 | 对照 MS-ASCMD 文档整理映射表（`eas/status.rs`） |
| 服务器 `Search` 不可用（Status=3） | 无法服务端搜索 | 本地 SQLite 搜索，够用 |
| S/MIME 解密在子进程 `security cms` 下的行为（钥匙串弹窗/无身份处理） | 解密失败 | **已验证（2026-12-22）**：正常 HOME + 钥匙串授权下真实 `smime.p7m` 解密成功（含内层 signedData 验签与签名者摘要）；失败时降级显示「加密邮件」提示。另：钥匙串私钥访问会弹 GUI 授权框，锁屏/无人时挂起；支持 `--pfx` + 密码（openssl cms）绕过 |
| 收件人没有 GAL 证书（外部地址/未配置证书的同事） | 无法加密 | 发信时报错并列出缺证书地址，由用户决定；可从签名邮件提取证书兜底 |
| 证书过期/轮换 | 加密失败或收件人解不开 | cert_cache 存 notAfter；过期自动重查 GAL；GAL 返回多张时选最新有效 |
| `security cms -S` / `openssl cms -encrypt` 组合的互操作性（算法、编码） | 对方客户端解不开 | 已实测（2026-12-22）：真实公司 pfx 经 eas-cli `send --sign --encrypt` 自发自收，回取附件经钥匙串解密+内层验签得 `decrypted_and_verified`，临时 `ca_file` 验证 EXAMPLE-CA 链通过；Apple Mail/对方客户端实际打开未单独执行 |
| EAS 12.0 是 2007 年代协议，某些服务器行为不标准（例如 `MoreAvailable`、空响应） | 兼容性 | spike 抓包作回归夹具；改动前后跑 decode 测试 |
| 文件夹 server_id 可能变化（如服务器重建） | 本地 folder 映射错 | `sync --folders` 刷新；按 name 可查 |
| Windows 原生证书库 CMS（CryptoAPI）行为与 macOS `security cms`/openssl 差异（编码、算法、证书链） | 解密/验签失败或互操作问题 | **已真机验证（2026-12-22）**：`<windows-test-host>` 交互式桌面会话验证原生 AES-128-CBC 加密、attached/detached 验签、`ca_file` 链校验与错误路径，以及真实联网 `sign`/`encrypt`/`sign+encrypt` 自发自收全链路；失败可回退 `pfx_path` + openssl |
| Windows 证书库多身份 / 无身份 / 智能卡 PIN 弹窗 / 非交互会话 | 选错身份、挂起或无法访问私钥 | 按邮箱 + 有效期选最新；`[smime] cert_thumbprint` 消歧；文档说明交互式桌面会话要求与智能卡/PIN 提示 |
| Windows 无 `openssl`（pfx 路径与部分验证依赖） | 工具链不完整 | 原生证书库作为默认后端，收信解密/验签与原生签名不依赖 openssl；pfx 路径与收件人证书元数据解析（`openssl x509`）仍需 openssl，错误提示安装 |
| 草稿 Sync 行为（**P11a 已验证 2026-12-23**） | 草稿创建/编辑失败或字段丢失 | **已实测并定稿**：Add 必须 `Body.Type=4` 完整 MIME（附件/HTML 支持）；`Sync Change` 内容 no-op → 编辑用 Add+Delete 替换式；Drafts `FilterType=0`；详见 §4.3「草稿（P11）」与 `docs/eas-notes.md` P11a |
| 替换式编辑部分失败（新 Add 成功、旧 Delete 失败） | 草稿箱出现新旧两份草稿 | 退出码 0 + `old_draft_deleted=false` warning + 新旧 ServerId；不重试 Add；提示手动删旧；离线和真实验收覆盖 |
| `draft send` 先 `SendMail` 后删草稿的部分失败（删草稿失败/超时） | 草稿残留；重跑会重复发信 | 输出 `sent=true, draft_deleted=false` + warning 且退出码 0；不自动重试 SendMail；提示手动 `draft delete` |
| 服务器草稿 Bcc 不可往返（MIME Bcc 被接受但 Sync 不返回） | CLI 读回的草稿缺少 Bcc | v1 草稿 `--bcc` 拒绝（`draft new/edit`）；`draft send --bcc` 仅发送时加入 MIME；文档标注；外部客户端草稿如有 Bcc 本 CLI 不感知 |
| 服务器草稿原生正文类型不可见（Sync Body.Type 仅为偏好） | HTML/纯文本判定错误 | CLI 创建/编辑时本地记录 `body_is_html`；外部草稿用 Fetch Type=1 vs Type=2 内容差异判定；`draft edit/send` 按需 Fetch 全文 |
| 多客户端/并发编辑同一草稿（EAS 12.0 无版本号） | 后写覆盖先写 | 替换式编辑基于本地缓存重建完整 MIME；建议先 `sync -f 草稿箱`；文档说明 last-write-wins；替换后 ServerId 变化 |
| 读信格式展示（P15）：HTML 为主、纯文本降级失真（§2 抽样） | 人和 agent 都读不懂表格/排版 | 共享 HTML→AST 解析（`html_doc.rs`），human 终端富文本、`--agent` 结构化 blocks/表格 JSON、`--open` 浏览器完整预览；旧 `--html`/`--json` 保留兼容 |
| S/MIME 加密邮件解密只产出纯文本 | 约半数邮件无法按 HTML 原貌展示，表格/内嵌图丢失 | P15 前置扩展 §6.1.6：解密/验签保留 `InnerMime`（HTML + CID 附件 + 普通附件），human/agent/--open 共用；仅纯文本时标注降级；不回退外层正文；`--json`/`--html` 旧行为不变 |
| `--agent`/`--open` 表格与合并单元格还原不准确 | 行列错位或表头误判 | DOM 解析 + `rowspan`/`colspan` 展开及上限（行/列/单元格/span）与 `spans` 归属；表头仅用 DOM/行内样式判定并保留 `headers=[]` 分支；嵌套表扁平化；复杂表降级 + warning |
| `--open` 本地 HTML 预览的脚本/远程资源/CSS 污染 | 隐私泄露、本地文件暴露或头信息栏被样式破坏 | DOM allowlist 净化（剥 svg/math/base/meta/link/事件/危险 URL）+ CSS 声明白名单；默认阻止远程资源并占位，`--allow-remote` 仅放行 HTTPS 图片；严格 CSP + sandbox iframe；头栏 HTML 转义；仅清理带有效 marker 的预览目录 |
| `--open` 内嵌图片/附件 Fetch 失败或大附件拖慢 | 页面缺图/等待超时 | 仅 Fetch 正文引用的内嵌图片（本地优先、幂等 Fetch）；失败显示占位 + warning；普通附件只列清单和 `download --id` 提示；浏览器启动失败仍输出 `index.html` 绝对路径 exit 0；`--print-path` 输出 `index.html` 绝对路径 |
| `read` 默认 human 输出变更破坏旧文本解析脚本 | 依赖旧格式的脚本解析失败 | `--json` 保持旧原始字段；**`--html --json` 保持旧语义**；`--agent` 作为新语义接口；CHANGELOG/README/skill 明确说明并保留 `--html` |
| P15 新依赖（HTML DOM/CSS/宽度）离线构建与 Windows launcher | `--offline --locked` 构建失败或浏览器打不开 | §3.2 明确选型；协调者联网预热 cargo cache/vendor 并锁定 `Cargo.lock`；Windows 增补 `Win32_UI_Shell`；Linux best-effort 不在验收范围 |

## 11. 参考资料

- MS-ASWBXML（WBXML 编码/token 表）：`https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-aswbxml/`
- MS-ASCMD（EAS 命令）、MS-ASHTTP（HTTP 头/认证）、MS-ASAIRS（AirSyncBase）、MS-ASEMAIL
- 参考实现：`pyactivesync`（PyPI 0.17.0，含完整 WBXML token 表与 16.1 客户端实现；已下载于 `<local-spike-dir>/ref/`）
- spike 脚本与样本：`<local-spike-dir>/{spike.py,spike2.py,spike3.py,spike4.py,spike5.py,responses/}`
