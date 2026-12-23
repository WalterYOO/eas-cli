# eas-cli 设计文档

- 状态：草案 v0.3（2026-12-23）
- 配套文档：[PLAN.md](PLAN.md)（开发计划）
- 协议验证依据：`~/scratch/2026-12-21-eas-spike/`（spike 脚本与抓包响应，2026-12-21 实测）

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
- EML 导出（P12）：按需从服务器取完整原始 MIME 写出 `.eml`（保留原始头、附件与 S/MIME 原始信封）；EML 导入列入 P13，先做协议 spike 再决定是否实现

### 1.3 非目标

- 不做 GUI / TUI 界面（纯 CLI，可选 `--json` 供脚本消费）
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
| Search | 服务器对 `Search(Store=Mailbox)` 返回 `Status=3`，**不依赖它**；搜索走本地 SQLite |
| S/MIME | 部分邮件正文为空（`EstimatedDataSize=0`）+ 附件 `smime.p7m`（加密）；`security find-identity -v -p smime` 有 2 个有效身份 |
| 收件人证书 | `ResolveRecipients` + `CertificateRetrieval` 可从公司 GAL 取到 DER 证书：实测 `alice@example.com`、`bob@example.com`、`carol@example.com` 各返回 1 张（EXAMPLE-CA 签发、EKU 含 E-mail Protection、KeyUsage 含 Key Encipherment，有效期 2030/2031）；外部地址 `test@example.com` 无 Response 项。**每个收件人必须是一个单独的 `<To>` 元素**（把多个地址拼进一个 `<To>` 字符串时服务器只回 `Status=1`、没有 Response） |
| EML / 原始 MIME（P12 实测 2026-12-23） | `ItemOperations Fetch` 的 Options **同时**带 `AirSyncBase:BodyPreference{Type=4, TruncationSize, AllOrNone=0}` 与 `AirSync:MIMESupport=2` 时，返回 `AirSyncBase.Body{Type=4, Data=<完整原始 RFC822 MIME，CRLF>}`（WBXML `STR_I` 文本，`EstimatedDataSize` 与实际长度一致）。样本：普通纯文本 217525 字符（`multipart/mixed`）、S/MIME 签名 169785 字符（`multipart/signed`，导出后 `openssl cms -verify -inform SMIME -noverify` 的 CMS 签名完整性验证成功，未校验证书链）、S/MIME 加密 483228 字符（`application/pkcs7-mime` base64）、带附件 262075 字符（`multipart/related`）。**只给 Type=4 不带 `MIMESupport=2`，或 `MIMESupport=1`** → 服务器静默回退 `Body.Type=1` 纯文本（加密信 Data 为空）；Fetch 忽略 `TruncationSize=1000` 与 `MIMETruncation=0/1`，不返回 `Truncated`。`Sync` 路径在 `MIMESupport=2` 且 `MIMETruncation` 省略/`8` 时也内联 `Body.Type=4` 原始 MIME（278KB 样本完整）；`MIMETruncation=0` → `Truncated=1` 无 Data，`6` → 截断约 51199 字符；本次探针的 `SyncKey=0` 请求带特定 Options 组合（`FilterType=6`/`MIMESupport=2`/`MIMETruncation`/`BodyPreference Type=4`）时返回 WBXML 仅含顶层 `Sync/Status=5`、无 `Collection/Commands`（不是 HTTP 空 body，也无邮件数据），不能泛化为「握手不能带 Options」——现有 Sync 初始同步带 Options（`MIMESupport=0`）正常，P12 不改 Sync。详见 `docs/eas-notes.md`「P12 EML 原始 MIME 实测」 |
| 其它观察 | 部分邮件正文是 HTML-only（text body 为空的情况需处理，见 §10 风险）；`DateReceived` 为 ISO-8601 UTC 字符串 |

> 抓包与最小实现：`~/scratch/2026-12-21-eas-spike/spike.py` ~ `spike5.py`，响应样本在 `responses/*.wbxml` / `*.json`。这些文件含真实邮件内容，仅作本地参考，不进 git。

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
    ├── terminal.rs           # （P10）终端隐藏输入与中断信号（Unix / Windows 分平台）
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
    │   ├── eml.rs            # （P12）EML 导出编排：原始 MIME Fetch、路径/权限、原子写
    │   ├── watch.rs          # Ping 长轮询编排 + 变化文件夹增量 sync + 事件输出
    │   └── certs.rs          # （P8）收件人证书查找/校验/缓存
    ├── html_text.rs          # 纯函数 HTML → 可读文本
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
| 平台 API（仅 Windows） | `windows-sys` | 凭据管理器、控制台输入/信号、`crypt32` 原生证书库 CMS |
| 平台 API（仅 Unix） | `libc` | `target.'cfg(unix)'.dependencies`；信号/self-pipe/poll |

> 不引入 tokio/reqwest：串行 CLI 用不上 async，`ureq` 足够且编译快。
> Windows 构建需要 MSVC Build Tools（`rusqlite` bundled 与 `ring`/rustls 需要 C 编译器）。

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

取原始 MIME（P12 EML 导出）：
```xml
<ItemOperations xmlns="ItemOperations">
  <Fetch>
    <Store>Mailbox</Store>
    <CollectionId xmlns="AirSync">{folder_id}</CollectionId>
    <ServerId xmlns="AirSync">{server_id}</ServerId>
    <Options>
      <BodyPreference xmlns="AirSyncBase">
        <Type>4</Type>
        <TruncationSize>10000000</TruncationSize>
        <AllOrNone>0</AllOrNone>
      </BodyPreference>
      <MIMESupport xmlns="AirSync">2</MIMESupport>
    </Options>
  </Fetch>
</ItemOperations>
```
- 实测（2026-12-23）：`BodyPreference/Type=4` **必须**配合 `AirSync:MIMESupport=2`（WBXML 中 `MIMESupport` 在 AirSync 页，服务器接受它出现在 ItemOperations `Options` 内）；缺少 `MIMESupport` 或值为 `1` 时服务器静默返回 `Body.Type=1` 纯文本（加密信 Data 为空）。
- 成功响应 `Body{Type=4, EstimatedDataSize, Data}`：`Data` 是完整原始 MIME 文本（CRLF，WBXML `STR_I`），包含原始头、`multipart/*` 分段、附件与 S/MIME 原始信封（加密信为 `application/pkcs7-mime` base64，不自动解密；签名信保留 `multipart/signed`）。
- Fetch 不按 `TruncationSize`/`MIMETruncation` 截断（实测 `TruncationSize=1000` 仍返回完整 MIME，响应无 `Truncated`）；客户端仍必须校验 `Body.Type==4`、`Data` 非空、`Truncated` 缺失或明确为假，否则报协议错误，不能把回退的纯文本当 `.eml` 写出。
- **字节保真**：现有 `wbxml/reader.rs` 的 `STR_I` 默认用 `String::from_utf8_lossy`，`item_ops.rs` 对 `OPAQUE` 也做有损转换（为 Sync 容错）；EML 导出必须走**严格解码路径**：任何非法 UTF-8 的 `STR_I` 立即返回 `Error::Protocol`（不改现有 Sync 的容错行为）；`OPAQUE` 保留原始字节不做 UTF-8 转换。严格模式还必须拒绝静默丢内容：同一元素内混合 `STR_I` 与 `OPAQUE`、重复 `OPAQUE`、`AirSyncBase:Data` 含非文本子元素均报协议错误；连续合法 `STR_I` 仍按顺序拼接。解析返回 `Vec<u8>`（MIME 原始字节），`Text` 严格解码后按原 UTF-8 字节写出，`OPAQUE` 原样写出；不 trim、不做换行归一化。
- `EstimatedDataSize` 校验：必须存在且为合法十进制整数（单位按**字节**），并与 `Data` 实际字节数一致；缺失/非法/不一致、`Truncated=1`/空值/未知值、`Data` 为空均报 `Error::Protocol`。
- 不改现有 `Sync` 请求（保持 `MIMESupport=0`）和本地 schema：导出按需联网 Fetch，不在本地缓存 raw MIME。`Sync` 路径的 `MIMESupport=2` 行为只作为备选记录（见 §2 与 `docs/eas-notes.md`）；本次探针带特定 Options 的 `SyncKey=0` 返回 `Status=5` 仅作观察，不能泛化为正常 Sync 不能带 Options。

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
- 新建后执行一次 Drafts 增量 Sync（用变更响应返回 key）读回服务器规范化结果（含附件 `FileReference`/`EstimatedDataSize`、`DateReceived`、`Read=1`、`MessageClass=IPM.Note`、To 合并为逗号串等）并写本地；若这次 Sync 失败或未带回附件引用：草稿已创建，输出 `server_id` + warning，不重试 Add；本地行不得把附件当作可用字节（需标记待 Fetch，后续 `draft send/edit` 重新 Fetch，取不到则拒绝）。
- 远端 Add 成功但本地插入行失败或 Add 后 DB 读回/ServerId 冲突：退出码 0，输出 `id=null`（可空）或 `server_id` + warning，不重试 `draft new`（`sync -f 草稿箱` 导入）；不得因本地读错误返回非零诱发重复 Add。
- 附件：MIME `multipart/mixed` 支持；Sync 返回 `AirSyncBase.Attachments`（DisplayName/FileReference/EstimatedDataSize/Method=1/IsInline）；`ItemOperations Fetch` 取回字节与上传一致（EstSize 与实际字节数可能相差 1 字节，与 P4 一致）。
- 草稿默认 `Read=1`（即使 MIME/ApplicationData 未设 Read）；`DateReceived` 为服务器创建时间；`From` 取 MIME 的 From，缺省时为空。

**Edit（替换式编辑）**
- EAS `Sync Change` 实测对草稿 Subject/To/Cc/Body/附件全部不生效（字段式、MIME 式、带/不带 ClientId、带/不带 GetChanges 均返回 item Status=1 但 Sync 读回原值；只有 `Email.Read` 生效），因此不使用 Change。
- 流程（全量替换）：
  1. 解析草稿箱目标，读取本地草稿；正文不全时按既有 Fetch 逻辑补全；需要保留的现有附件始终按当前 `FileReference` 经 `ItemOperations Fetch` 取字节（不信任 `local_path`/本地缓存，引用不可验证或变化同样重新 Fetch）。
  2. 按合并后的字段构造完整新 MIME（To/Cc/Subject/正文/HTML/附件），执行 Sync Add（同新建，带新 ClientId）。
  3. Add 成功后立即 Sync Delete 旧 ServerId（`DeletesAsMoves=0`）。
  4. 本地：删除旧行，增量 Sync Drafts 读回新行（或先写新行再同步）；若清理旧草稿失败，见下方部分失败语义。
- 字段语义：`--to/--cc/--subject/--body` 省略表示不变，空字符串/空列表清空；`--html`/`--text` 切换正文类型（默认保持原类型）；附件：未给 `--attach` 保留现有附件，`--attach PATH` 替换全部附件，`--no-attach` 清空。没有任何修改时拒绝并报输入错误。
- 部分失败（替换式编辑特有）：
  - Add 新草稿失败：旧草稿保持不变，直接报错。
  - Add 成功但 Delete 旧草稿失败：**退出码 0**，输出 `server_id`（新草稿）、`old_server_id`、`old_draft_deleted=false` + warning，保留本地旧行并写入新行；不重试 Add（避免多份草稿）；提示手动 `draft delete <旧>`。
- 因为 ServerId 会变化，成功后本地映射/顺序序号以新行为准（`sync -f 草稿箱` 可再校正）。
- Add 响应返回的 ServerId 与旧草稿（或本地已有草稿）冲突时，在 Delete 旧草稿前拒绝；因远端 Add 已返回 ServerId，按部分成功退出码 0，输出 `server_id`、`old_draft_deleted=false` + warning，保留旧草稿与本地行，提示先 `sync`、不要重试 `draft edit`/`draft new`。
- Add 成功但本地插入新行失败：不删除旧草稿、保留本地旧行，退出码 0，输出 `id=null`、新 `server_id`、`old_draft_deleted=false` + warning，不重试 `draft edit`；`sync -f 草稿箱` 导入新草稿后按需删旧。Add+Delete 成功但本地删旧行失败：`old_draft_deleted=true` + warning，提示 `draft delete <旧> --id --local` 清理陈旧行。

**Delete（删除草稿）**
- `Commands/Delete{ServerId}`，固定 `DeletesAsMoves=0` 永久删除（实测 `DeletesAsMoves=1` 会把草稿移入 Trash/已删除并生成 `4:<后缀>`；草稿删除不进已删除）。`draft delete` 与 `draft send`/替换式编辑清理共用。
- 响应 `Responses/Delete{ServerId, Status}` 校验同 Add；成功后直接删除本地行及附件（服务器不在增量 Sync 回传 Delete 事件），保存新 SyncKey。
- 远端 Delete 成功但本地删行失败：退出码 0，输出 `deleted=true, local_removed=false` + warning，失效本地缓存正文，提示不要重试远端删除，用 `draft delete <server_id> --id --local` 恢复本地行。
- `draft delete <TARGET> --local`：只清理本地草稿行/附件（不联网、不取密码、不改 SyncKey），用于远端已删除但本地清理失败的恢复；输出 `deleted=false, local_removed=true` + warning（远端草稿可能仍存在）；本地行不存在或已变化则报错（提示先 sync）。

**正文/HTML 读取**
- 草稿 Sync（`BodyPreference Type=1`）返回纯文本（HTML 草稿会被服务器转换为纯文本，如 `<b>html</b>` → `hello html draft`）；`ItemOperations Fetch`：Type=1 返回纯文本，Type=2 对 HTML 草稿返回原始 HTML，对纯文本草稿返回原文（不包装 HTML）。
- Sync 的 `Body.Type` 只是请求的偏好类型（请求 Type=2 时纯文本草稿也标 Type=2），不能单独判定原生类型；`body_is_html` 在 CLI 创建/编辑时本地记录；对服务器上已有草稿，可通过比较 Fetch Type=1 与 Type=2 内容判定（不同→HTML），或在 `draft send/edit` 前按需 Fetch 并缓存 `body_html`。
- 长正文：Sync `TruncationSize=8000` 会截断（实测 20000 字符 Body Truncated=1、EstSize=20000、Data 7999），`read --fetch`/`draft send`/`draft edit` 需 Fetch 全文（Type=1/2，trunc 50000）后使用。
- Fetch 必须校验响应包含请求的类型/项且 Data/状态完整；缺 Data 不能当空串（Type=2 存在但为空且 Type=1 非空时按纯文本处理，不得标 HTML/清空正文）；Sync 带 body 时无条件失效本地 HTML 缓存/`body_is_html`（文本不变时 HTML 也可能变化），不能用旧 `body_html` 发送或编辑；Add 后任何本地读取/冲突失败不得返回非零退出（统一保留远端结果 + warning）。`draft edit` 显式提供新正文（`--body/--body-file`）时无需 Fetch 旧正文。显示名地址（如 `Bob <bob@example.com>`）在草稿编辑/发送时按邮箱地址正确解析并保留可显示形式；附件保留时尽量保留 `is_inline`/`Content-ID`，底层 Fetch 错误保留 Auth=3/Network=4 分类。

**Send（发送草稿）**
- EAS 12.0 无「发送已有草稿」命令；`draft send` 从本地/服务器草稿构造 `OutgoingMail`（From=账号邮箱，To/Cc 来自草稿，`--bcc` 仅本次发送，Subject/Body/HTML 来自草稿，附件始终按当前 `FileReference` 经 ItemOperations Fetch 取字节（不信任 `local_path`）），复用 P5/P8 的 MIME 与 S/MIME 管线（`--sign/--encrypt/--pfx/--pfx-pass-stdin`、`[smime] default_mode`）。草稿在服务器上是明文/未签名内容，签名加密只在发送时做。
- 顺序：SendMail（非幂等、不重试）→ HTTP 200 后对草稿箱执行 Sync Delete（`DeletesAsMoves=0`）并删本地行。
  - SendMail 失败：草稿保留，直接返回错误（不删草稿）。
  - SendMail 成功但删草稿失败：**退出码 0**，输出 `sent=true, draft_deleted=false` + warning（错误原因与手动 `draft delete` 提示），保留本地行；严禁自动重试 SendMail 或把该情况当失败让脚本重跑（会重复发信）。
- 发送前至少要有 1 个收件人（To/Cc/`--bcc`），否则报输入错误且不调用 SendMail。
- 外部 S/MIME 草稿（`smime` 标记为 signed/encrypted 或检测到 `smime.p7m`/`smime.p7s` 等 S/MIME 附件特征）不支持 `draft edit`/`draft send`，明确拒绝并提示（`draft delete` 仍可删除），避免把 S/MIME 载荷当普通附件发出。
- 附件必须始终按当前 `FileReference` 经 ItemOperations Fetch 取字节（不信任 `local_path`/本地缓存，引用缺失/不可验证/变化时同样 Fetch）；取不到则拒绝发送/编辑，绝不静默按 0 附件发送或删除草稿。
- 远端 SendMail 成功但删草稿的本地删行失败：退出码 0，`sent=true, draft_deleted=true, local_removed=false` + warning，失效缓存正文，提示绝不重跑 `draft send`，用 `draft delete <server_id> --id --local` 清理陈旧行。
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
- `read` 命令发现 `body_state=partial`/`missing` → 现场 `ItemOperations Fetch` 更新并落库；纯文本仍缺失/为空时回退 Fetch HTML，转成文本写回 `body_text` 并缓存 `body_html`
- `read --html` 读取/展示原始 HTML（缓存优先，`html_state != full` 或 `--fetch` 时刷新；`--html --fetch` 同时刷新纯文本与 HTML）；服务器返回显式非 `Type=2` 的正文不写入 `body_html`
- S/MIME 加密邮件沿用原策略：自动不 Fetch 正文/HTML，保留加密提示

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
- 密码来源（一次性引导）：Obsidian 笔记 `个人/账号/邮箱.md` 里的「Mac 专用密码」；客户端运行时不依赖 Obsidian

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
  read [TARGET] [-f FOLDER] [--id] [--latest [--reverse]] [--fetch] [--html] [--json]
                             读邮件正文；TARGET 默认文件夹内顺序序号（1=最新），--latest 取最新（配 --reverse 取最旧），
                             --id 按本地 id / ServerId 唯一前缀；正文不全时自动 ItemOperations 取全文；
                             纯文本缺失/为空时自动 Fetch HTML 并转成可读文本；--html 输出原始 HTML（--html --fetch 同时刷新两者）；
                             S/MIME 自动尝试解密/验签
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

EML（P12）
  export <TARGET> [-f FOLDER] [--id] [-o PATH] [--json]
                             联网 ItemOperations Fetch 原始 MIME 并写出 .eml（不改业务数据；
                             TARGET 规则同 download：--id 为布尔开关，按当前账号范围解析本地 id / ServerId
                             唯一前缀并忽略 -f；否则为文件夹内顺序序号，默认收件箱）；
                             默认写到 <data_dir>/eml/<safe_account>-<account_id>/<safe_server_id>.eml
                             （已存在则追加 -2/-3…，原子不覆盖）；-o 指定目标文件（父目录自动创建，已存在则原子替换）；
                             响应非 Body.Type=4 / Data 为空 / Truncated=1 / 长度不符均报协议错误；
                             严格 UTF-8 解码 + 私密临时文件 + 原子发布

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
  draft delete <TARGET> [--id] [--local] [--json]
                             永久删除草稿（Sync Delete，DeletesAsMoves=0）；--local 仅清理本地草稿行（远端已删后的恢复，不联网）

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
- 默认 `human` 输出（对齐表格），`--json` 输出结构化字段
- 退出码：0 成功；1 一般/配置/数据库/输入错误；2 用法错误（clap）；3 认证失败；4 网络错误；5 协议/WBXML/服务器 Status 错误；130/143 被 SIGINT/SIGTERM 中断
- 全局选项：`--config PATH`、`--json`（错误写 stderr，不污染 stdout）、`-q/--quiet`（作用于 `sync`/`watch`）；`send --html` 表示正文按 text/html 发送（不是渲染选项）
- 草稿命令固定操作草稿箱（Type=3，不使用 `-f`）：`TARGET` 默认草稿箱内顺序序号（1=最新），`--id` 走既有规则；查看草稿用 `list -f 草稿箱` / `show -f 草稿箱` / `read -f 草稿箱`。`draft new/edit` 不支持 `--bcc`（EAS Sync 不回传 Bcc，无法往返），`--bcc` 仅 `draft send` 本次生效；`draft new/edit` 的 `--body`/`--body-file` 可省略（可只存收件人或主题）；`draft edit` 成功后 ServerId 会变化（替换式 Add+Delete），输出含新/旧 `server_id` 与 `old_draft_deleted`。远端成功但本地写库失败时 `/json` 的 `id` 可为 `null`（human 显示 `(not saved locally)`），输出保留 `server_id` 等远端结果 + warning 且不重试远端变更；`draft delete --local` 可清理远端已删后的陈旧本地行
- EML 导出：`export` 的 human 输出一行 `Exported <bytes> bytes to <path>`（只打印路径与字节数；不打印原始 MIME 头/正文）；`--json` 只允许输出本地缓存元数据：`id`（本地数字 id）/ `folder_id`（本地数字 folder id）/ `folder_server_id`（Fetch 使用的文件夹 ServerId）/ `server_id` / `subject`（本地 subject，NULL 时输出 `null`）/ `path`（实际写入的绝对路径）/ `bytes`（实际写入字节数）/ `body_type`（应为 4）/ `truncated`（应为 false）。stdout、stderr 与错误链都不得包含原始 MIME 头/正文或服务器响应片段（`export` 若复用会附带脱敏响应片段的 transport 错误，需屏蔽为仅状态码/上下文；用含敏感哨兵的合成响应测试）。默认文件名使用与附件相同的 sanitize 规则，路径不逃逸数据目录；默认路径为 `<data_dir>/eml/<safe_account>-<account_id>/<safe_server_id>.eml`（`account_id` 为本地 `account.id`，避免清洗后同名账号碰撞），默认文件已存在时原子发布失败并追加 `-2`/`-3`… 不覆盖，`-o` 显式覆盖已有文件走原子替换；`--id` 沿用 `resolve_cli_target`（当前账号范围、忽略 `-f`），`-o` 目标是目录/symlink/junction/reparse point 时报输入错误。导出的是服务器存储的原始 MIME（不重新编码、不改 CRLF、不重新签名/解密）
- 导出写盘：默认目录逐级校验/用 `secure_fs::create_private_dir`（0700 / Windows 私密 DACL）创建；临时文件用 `secure_fs::write_private_file`（创建即 0600 / Windows 私密 DACL，不覆盖已有；Unix 写入/flush 失败须清理自己创建的临时文件），默认路径用**原子不覆盖发布原语**（已存在则重选 `-2`/`-3`，不能先检查再 rename），`-o` 用 `secure_fs::replace_file` 允许覆盖；失败清理本次临时文件且保留已有目标文件。复用 `Store::open` 既有打开/迁移流程（允许初始化/迁移 schema，不新增 schema 变更），导出过程不写任何业务数据（message/attachment/folder/sync_state 不变）
- EML 导入（P13，**暂不实现**）：命令与语义见 §7.2，先由协议 spike 决定；P12 不提供 `import` / `send --eml`
- 不打印任何密码

---

## 7. MIME 构建（发信）与 EML 导出（P12）

- 用 `mail-builder`：
  - headers：From = 账号邮箱；To/Cc/Bcc 逗号分隔；Subject（库做 RFC 2047 编码）；Date（RFC 2822）；Message-ID（`<uuid@domain>`）；MIME-Version
  - body：`text/plain; charset=utf-8` 或 `text/html`；`--html` 时 content-type 换 html
  - Bcc：EAS raw SendMail 没有独立信封参数，`Bcc` 头必须写入提交给服务器的 raw MIME（否则服务器无法路由 Bcc 收件人）；CLI 的 dry-run/JSON/human 输出不展示 Bcc 地址（只显示数量），避免本地泄露
- 附件：`multipart/mixed`，每段 `Content-Disposition: attachment; filename=...`，base64
  - 统一 CRLF
- 12.0 SendMail 不需要 WBXML 包装（spike 已验证 raw message/rfc822 200）
- 发送后本地不做 opimistic 插入；等下次 `sync` 在 Inbox/已发送里看到

### 7.1 EML 导出（P12）

目标：把服务器上的一封邮件按原始 MIME 导出为 `.eml`（RFC 822 字节，CRLF），可归档、导入其它客户端或作为证据；加密信保持原始 `smime.p7m`，签名信保持原始 `multipart/signed`（不重新封装）。

- 协议：`ItemOperations Fetch`，`Options` 里同时给 `BodyPreference{Type=4, TruncationSize=10000000, AllOrNone=0}` 与 `AirSync:MIMESupport=2`（§4.3）。只给 Type=4 会被服务器静默降级成 Type=1，因此解析层必须严格校验 `Body.Type==4`。
- 严格解码（字节保真）：
  - `wbxml/reader.rs` 现有默认是 `from_utf8_lossy` 容错；为原始 MIME 增加严格解码入口（如 `decode_strict` 或 `WbxmlReader::strict()`），遇到任何非法 UTF-8 的 `STR_I` 返回 `WbxmlError`→`Error::Protocol`；现有 Sync 等调用保持原容错行为不变。
  - 严格模式同时拒绝：同一元素内混合 `STR_I` 与 `OPAQUE`、重复 `OPAQUE`、`AirSyncBase:Data` 含非文本子元素；连续合法 `STR_I` 仍按顺序拼接。
  - `OPAQUE` 值不解码为字符串，保留原始字节；`Data` 为 `Text` 时严格 UTF-8 解码后取原字节，为 `Opaque` 时原样使用。最终返回 `Vec<u8>` 原始 MIME 字节，不 trim、不做换行归一化。
- 纯函数（`eas/item_ops.rs`）：
  - `build_fetch_raw_mime_request(folder_id, server_id) -> Result<Vec<u8>>`（WBXML）
  - `parse_fetch_raw_mime_response(&[u8]) -> Result<Vec<u8>>`：严格解码后校验 `ItemOperations.Status=1`、`Response/Fetch.Status=1`（若存在）、`Properties/AirSyncBase.Body`、`Body.Type==4`、`Data` 非空；`Truncated` 必须缺失或明确为 `0`/`false`（`1`/`true`/空值/未知值均报错）；`EstimatedDataSize` 必须存在、为合法十进制整数且等于 `Data` 的实际字节数（缺失/非法/不一致均报错）；返回原始 MIME 字节。
- 服务编排（`service/eml.rs`）：
  - target 解析复用 `service::read::resolve_cli_target`：`--id` 为布尔开关，在当前账号范围解析本地 id / ServerId 唯一前缀并忽略 `-f`；否则按文件夹顺序序号（默认收件箱）。取本地 `message.folder_id`（JSON `folder_id`）、`folder.server_id`（JSON `folder_server_id`，Fetch 的 CollectionId）与 `message.server_id`；本地无此邮件时提示先 `sync`。
  - 走现有 transport 发 Fetch，不需要额外认证流程。复用 `Store::open` 既有打开/迁移流程（允许初始化/迁移 schema，不新增 schema 变更），但导出过程不写任何业务数据（`message`/`attachment`/`folder`/`sync_state` 行不变）。
  - 路径：
    - 默认：`<data_dir>/eml/<safe_account>-<account_id>/<safe_server_id>.eml`（`safe_account` 为入库时已 ASCII 小写规范化的邮箱按附件 sanitize 规则清洗，`account_id` 为本地 `account.id`，用于区分清洗后同名的不同账号；两者与 `safe_server_id` 均校验不逃逸/Windows 保留名/大小写碰撞）；逐级创建缺失目录（`create_private_dir` 只建单级，已存在目录须先校验为真实目录且非 symlink/junction/reparse point，不安全组件报错；默认 `eml` 树权限 0700 / Windows 私密 DACL）；若目标文件已存在，依次尝试 `<safe_server_id>.eml`、`<safe_server_id>-2.eml`、`<safe_server_id>-3.eml`…（有上限，耗尽报错；按平台/卷等价规则判断大小写与 Unicode 规范化碰撞）**不覆盖**。
    - `-o PATH`：目标文件路径（目录/symlink/junction/reparse point 报输入错误），缺失父目录创建，已存在的目标文件允许原子替换。
  - 写盘：
    - 默认路径**不覆盖发布必须原子**：新增/复用 `secure_fs` 的不覆盖发布原语（Unix `link(2)`+删除临时或 `renamex_np(RENAME_EXCL)`/`renameat2(RENAME_NOREPLACE)` 等可用原子原语；Windows `MoveFileExW` 不带 `REPLACE_EXISTING`），目标已存在时返回 `AlreadyExists` 并由上层重选 `-2`/`-3` 后缀重试，不能先检查再 `replace_file`（并发窗口）；`-o` 才调用允许覆盖的 `replace_file` 原子替换。**默认发布必须使用具有原子不覆盖语义的系统原语**；平台或文件系统不支持时报错，保留已有目标并清理临时文件；目录锁只能作为辅助措施，不能作为唯一保证；补原语不支持时返回错误、保留已有目标并清理临时文件的测试。
    - 同目录临时文件用 `secure_fs::write_private_file`（创建即 0600 / Windows 私密 DACL，`create_new`）；`write_private_file` 在 Unix 上若已 `create_new` 创建成功但后续 write/flush/权限收紧失败，必须删除自己刚创建的临时文件（不得删除预存在文件）；成功后的临时文件由导出侧在替换/发布失败时清理。任何失败保留已有目标文件、不落半成品。
  - 错误/隐私：错误信息不含 MIME 正文/头、不含服务器响应片段；`export` 若复用会把响应片段带进错误的 transport 错误，需屏蔽为仅状态码/上下文（用带敏感哨兵的合成响应验证 stdout/stderr/错误链无泄漏）。
- CLI/输出：`export <TARGET> [-f FOLDER] [--id] [-o PATH] [--json]`；human 只输出 `Exported <bytes> bytes to <path>`；JSON 仅含本地缓存元数据 `id` / `folder_id` / `folder_server_id` / `server_id` / `subject`（NULL→`null`）/ `path`（实际绝对路径）/ `bytes`（实际文件字节数）/ `body_type`（4）/ `truncated`（false）。退出码：输入/文件/DB 错误 1，clap 用法错误 2，认证 3，网络 4，协议 5。
- 不做：不解密、不验签、不重新生成 Message-ID/Date、不把 raw MIME 缓存进 DB；离线不能导出（必须联网）

### 7.2 EML 导入（P13 候选，先 spike 再决定）

**范围决定**：P12 只做导出（只读、协议已实测）。导入会写邮件（发信不可逆 / 草稿会落到服务器），且有未验证的服务器行为，列为 P13；当前不提供任何导入命令。P13 先做 13a spike（主控联网、合成 `.eml`、自发自收并清理），结果回填后再决定实现哪种形态。

候选形态：

1. **草稿导入（优先候选）**：`draft import <FILE.eml> [--json]` —— 读 `.eml` 原始 MIME，走 P11a 已验证的 `Sync Add AirSyncBase.Body{Type=4, Data=<MIME>}` 建服务器草稿（不直接发信；用户可在网页/其它客户端检查后再发）。需 spike：MIME 里的 `From`/`Date`/`Message-ID`/`Bcc` 服务器如何处理，带 `smime.p7m`/`multipart/signed` 的草稿能否创建与读回，超大附件限制；并评估 P11 的 `draft edit`/`draft send` 会重建 MIME，对导入的签名信、加密信与 Bcc 有什么影响。
2. **直接发信**：`send --eml <FILE.eml>` —— 原始 MIME 直接走 `SendMail`。需 spike（必须用 P12 `Body.Type=4 + MIMESupport=2` Fetch 取回并与导入前逐项/逐字节比对原始 MIME，分别记录 CMS 签名实体完整性 `cms_integrity_ok`（`-noverify`）与证书链可信性 `chain_trusted`；证书链失败不等于服务器改写；核对加密信封能否识别；无法取回时标记未验证）：服务器是否重写/拒绝与认证账号不一致的 `From`，收件人是否只取 MIME 头（是否需要 `--to` 覆盖/拒绝 `--bcc`），是否改写 `Date`/`Message-ID`，加密信能否透传，大小限制。

签名语义需分清（不能笼统说「改头就坏签名」）：
- `multipart/signed` 的 CMS 签名保护的是被签名的 MIME 实体（正文/附件段），外层 `From`/`Date`/`Subject` 等头不在 CMS 签名范围内；改写外层头不必然破坏 CMS 签名，但可能破坏 DKIM 或收件端展示，仍不在未经验证时静默修改。
- 加密信（`application/pkcs7-mime` enveloped-data）应尽量原样透传；外层头处理需由 13a 实测。
- 草稿读回对比不能只看普通 Sync（P11a 已确认 Sync 不回传 Bcc、`DateReceived` 是创建时间，且字段可能不可见/被剥离/被改写）；13a 需在草稿 Add 后用 P12 的 `Body.Type=4` Fetch 取原始 MIME，与导入前 `.eml` 逐项/逐字节比对，分别判定「字段不可见」「服务器剥离」「服务器改写」，并分别记录 CMS 签名实体完整性（`cms_integrity_ok`，`-noverify`）与证书链可信性（`chain_trusted`；证书链失败不等于服务器改写）、核对加密信封能否识别；无法取得原始 MIME 时标记「未验证」。若 Sync 与 Type=4 Fetch 两条读取路径都不返回某字段，只能记录为「两条读取路径均不可见，服务器存储状态未确认」，不要臆断为剥离或改写。

若后续实现，通用约束：
- 默认原样透传字节（CRLF 不归一化），**不得**静默修改签名实体或加密正文；需要修改头时明确报错或要求显式选项
- `.eml` 解析失败/为空/超限/含不支持结构时拒绝并给可读错误；`--dry-run` 只做校验与摘要、不发送
- 草稿/发信输出不打印正文与 Bcc 地址；合成测试样本（含合成密钥、响应、日志）不入库
- Bcc 隐私验证：同一地址同时用作 To/Cc/Bcc 可能被服务器去重/合并，不能独立验证；需使用受控且可区分的自有地址/别名，没有该环境时在结论中记录为未验证
- 13a 测试需带唯一测试前缀；非幂等请求（Add/SendMail）超时不得自动重放；失败后按测试标识核查服务器残留并清理
- 13a spike 前不写实现任务书（13b/13c 待定）

## 8. S/MIME（P8）

### 8.1 收信：检测与解密 / 验签

- **检测**：Sync 到的附件里有 `smime.p7m`（enveloped-data，加密）或 `smime.p7s`（签名的 detached signature），且 `Body.EstimatedDataSize=0` → 记 `smime='encrypted'/'signed'`
- **解密路径**：macOS 自带 `security cms -D -i <file>` 可对 PKCS7 做解密/验签（自动使用登录钥匙串里的 S/MIME 身份，可能弹一次钥匙串访问授权）
  - 实现先用子进程调 `security cms -D -i`（零新依赖），解析输出 MIME，再把解出的正文覆盖显示
  - 如需更可控，再换 `Security.framework`（`objc2-security` / `security-framework` CMSDecoder）
- **验证样例**：spike 里 `sync_items` 的 `1:1:1tbiEXAMPLEID`（Subject 业务创新部…）附件 `smime.p7m`（FileReference `1:1tbiEXAMPLEID:1`，39498 bytes）
- **钥匙串**：`security find-identity -v -p smime` 已有 2 个有效身份
- **P8a 实现**（已完成）：`src/smime.rs` 负责检测、DER/MIME 嗅探、MIME 解码、`CommandRunner` 子进程封装（超时/错误脱敏）、openssl pfx 与 `security cms` 后端；`src/service/smime.rs` 负责附件取字节（本地 `local_path` 优先，否则 ItemOperations 幂等 Fetch）、0700/0600 临时文件清理，且**不把解密明文写回 DB**；`read` 自动解密展示，`smime show <id>` 聚焦输出；`--json` 的 `smime` 字段为结构化结果（`kind/status/backend/signer/body_text/warning/error`）。签名附件优先识别 opaque attached `signed-data`（`smime.p7s` 内嵌 eContent，支持 BER 不定长 ContentInfo）：即使服务器同时提供了外部 `Body` 文本，也以内嵌 eContent 为准验签并提取正文；内嵌正文为空或仅附件时不回退展示外层缓存正文/`read --html` 缓存 HTML；仅当附件是 detached 签名时才用外部候选正文验签，缺少原始签名 MIME 实体时通常得到 `verification_failed`，但会展示正文与签名者证书摘要（不冒充 valid）。解密成功后的内层载荷（普通 MIME、multipart/signed 或内层 opaque signedData，即使正文为空/仅附件）同样作为权威正文来源，不回退外层缓存正文/HTML。
- **真实钥匙串联调（2026-12-22 已完成）**：正常 HOME 且用户授权钥匙串时，`security cms -D` 成功解密真实 `smime.p7m`；`read`/`smime show` 对抽查的 7 封真实加密邮件均 exit 0，内层 signedData 得到 `decrypted_and_verified` 并提取签名者摘要；普通加密 MIME 得到 `decrypted`。最大件（13.5MB）约 17.9s 完成。联调中发现并修复无 `ca_file` 时 warning 重复拼接问题（`InspectedPayload.warning` 只保留 payload 解析级 warning，验签 warning 仅由 `verify.warning` 持有，`9d686e5`）。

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

实测结果（2026-12-22，`~/scratch/2026-12-21-eas-spike/spike7b.py`）：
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
| Windows 原生证书库 CMS（CryptoAPI）行为与 macOS `security cms`/openssl 差异（编码、算法、证书链） | 解密/验签失败或互操作问题 | **已真机验证（2026-12-22）**：4090-1win 交互式桌面会话验证原生 AES-128-CBC 加密、attached/detached 验签、`ca_file` 链校验与错误路径，以及真实联网 `sign`/`encrypt`/`sign+encrypt` 自发自收全链路；失败可回退 `pfx_path` + openssl |
| Windows 证书库多身份 / 无身份 / 智能卡 PIN 弹窗 / 非交互会话 | 选错身份、挂起或无法访问私钥 | 按邮箱 + 有效期选最新；`[smime] cert_thumbprint` 消歧；文档说明交互式桌面会话要求与智能卡/PIN 提示 |
| Windows 无 `openssl`（pfx 路径与部分验证依赖） | 工具链不完整 | 原生证书库作为默认后端，收信解密/验签与原生签名不依赖 openssl；pfx 路径与收件人证书元数据解析（`openssl x509`）仍需 openssl，错误提示安装 |
| 草稿 Sync 行为（**P11a 已验证 2026-12-23**） | 草稿创建/编辑失败或字段丢失 | **已实测并定稿**：Add 必须 `Body.Type=4` 完整 MIME（附件/HTML 支持）；`Sync Change` 内容 no-op → 编辑用 Add+Delete 替换式；Drafts `FilterType=0`；详见 §4.3「草稿（P11）」与 `docs/eas-notes.md` P11a |
| 替换式编辑部分失败（新 Add 成功、旧 Delete 失败） | 草稿箱出现新旧两份草稿 | 退出码 0 + `old_draft_deleted=false` warning + 新旧 ServerId；不重试 Add；提示手动删旧；离线和真实验收覆盖 |
| `draft send` 先 `SendMail` 后删草稿的部分失败（删草稿失败/超时） | 草稿残留；重跑会重复发信 | 输出 `sent=true, draft_deleted=false` + warning 且退出码 0；不自动重试 SendMail；提示手动 `draft delete` |
| 服务器草稿 Bcc 不可往返（MIME Bcc 被接受但 Sync 不返回） | CLI 读回的草稿缺少 Bcc | v1 草稿 `--bcc` 拒绝（`draft new/edit`）；`draft send --bcc` 仅发送时加入 MIME；文档标注；外部客户端草稿如有 Bcc 本 CLI 不感知 |
| 服务器草稿原生正文类型不可见（Sync Body.Type 仅为偏好） | HTML/纯文本判定错误 | CLI 创建/编辑时本地记录 `body_is_html`；外部草稿用 Fetch Type=1 vs Type=2 内容差异判定；`draft edit/send` 按需 Fetch 全文 |
| 多客户端/并发编辑同一草稿（EAS 12.0 无版本号） | 后写覆盖先写 | 替换式编辑基于本地缓存重建完整 MIME；建议先 `sync -f 草稿箱`；文档说明 last-write-wins；替换后 ServerId 变化 |
| EML 导出原始 MIME 的字节保真（**P12a 部分验证 2026-12-23**） | 导出的 `.eml` 非原始字节 | 实测普通/签名/加密/附件 4 类样本，`Body.Data` 为 CRLF 原文；签名样本导出后 `openssl cms -verify -inform SMIME -noverify` 的 CMS 签名完整性验证成功（`-noverify` 不校验证书链）。`Data` 经 WBXML `STR_I` UTF-8 文本传输，本次样本 MIME 全为 ASCII（因此字符数等于 UTF-8 字节数）；非 UTF-8 的 8bit 历史邮件未测。实现必须走严格解码（非法 UTF-8 报协议错误、`OPAQUE` 保留字节），`Body.Type!=4`/长度不符拒绝写出；验收需用同封独立 Fetch 原始字节比对，不能只靠验签成功推断整封原样 |
| EML 导出大邮件（50MB 附件未测） | 内存/超时/响应截断 | WBXML 响应整体进内存且无流式；实现必须整体校验 `Truncated`/`EstimatedDataSize` 与实际字节数后再写盘，失败不落半成品；大邮件真实验收按需另做并记录耗时/内存，必要时后续再评估上限提示 |
| EML 导出依赖服务器存储的 MIME | 与发件人原始字节可能有服务器侧差异 | 导出的是服务器存储的原始 RFC822 MIME；签名样本 CMS 验签成功只说明受保护 MIME 实体完整（不证明外层头与服务器存储版本外的一切）；不承诺修复服务器侧已有改写；文档注明「服务器存储版本」 |
| EML 导入服务器行为未测（P13） | From 伪造/被改写、Bcc 泄露、签名/加密语义、超大附件拒收 | P13 先做 13a spike（合成 `.eml`、自发自收、清理）再决定；用 P12 Fetch 比对导入前后原始 MIME；Bcc 用可区分地址验证（否则标未验证）；默认原样透传、不静默改签名实体/加密正文；未验证前不提供导入命令 |

## 11. 参考资料

- MS-ASWBXML（WBXML 编码/token 表）：`https://learn.microsoft.com/en-us/openspecs/exchange_server_protocols/ms-aswbxml/`
- MS-ASCMD（EAS 命令）、MS-ASHTTP（HTTP 头/认证）、MS-ASAIRS（AirSyncBase）、MS-ASEMAIL
- 参考实现：`pyactivesync`（PyPI 0.17.0，含完整 WBXML token 表与 16.1 客户端实现；已下载于 `~/scratch/2026-12-21-eas-spike/ref/`）
- spike 脚本与样本：`~/scratch/2026-12-21-eas-spike/{spike.py,spike2.py,spike3.py,spike4.py,spike5.py,responses/}`
- EML 原始 MIME 探针（P12a，仅本地 scratch，含真实邮件样本不入库）：`~/scratch/2026-12-23-eml-probe/`
