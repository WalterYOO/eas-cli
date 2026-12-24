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

## P4 实测（2026-12-22）

- **附件 Fetch**：ItemOperations Fetch by `AirSyncBase:FileReference` 返回 `ItemOperations.Data`（base64）；`smime.p7s` 2665 字节为 DER PKCS7 signedData；中文名 `.docx` 21729 字节可正常打开。
- **元数据大小差异**：Sync 里附件 `EstimatedDataSize` 与 Fetch 实际字节数可能不一致（实测 `smime.p7s` 2673 vs 2665，docx 21762 vs 21729）。下载成功以实际解码字节数为准，差异仅给 warning，不失败。
- **落盘**：默认 `attachments/<safe_server_id>/<safe_display_name>`（server_id 里的 `:`/`+` 等替换为 `_`）；重名（或清洗后同名）自动 `-2`/`-3` 后缀；重下同一附件复用 `local_path`；`-o PATH` 自动创建父目录；父目录组件若为 symlink 拒绝写入（防逃逸）；写文件为临时文件 + rename 原子写。

## P5 实测（2026-12-22）

- **SendMail 请求**：`POST ...?Cmd=SendMail&User=...&DeviceId=...&DeviceType=...&SaveInSentItems=1`，`Content-Type: message/rfc822`、`MS-ASProtocolVersion: 12.0`，body 为完整 raw MIME（CRLF）；HTTP 200 空 body 即成功；非幂等不重试。
- **投递验证**：发给自己的纯文本/中文主题/中文文件名附件/仅 `--bcc` 自己均到达 Inbox；附件回读字节一致（元数据 size 仍比实际大 1 字节，符合 P4 的 EstimatedDataSize 偏差）。
- **Bcc**：EAS raw SendMail 无独立信封参数，`Bcc` 必须写入 raw MIME 头才能被服务器路由（仅 Bcc 的测试信成功到达）；CLI 用户可见输出只显示数量，不打印 Bcc 地址。
- **`SaveInSentItems=1` 在本服务器（mail.example.com）不生效**：`sync -f 已发送` 无新增；query 参数顺序（尾/首）与值 `1`/`true` 均测过；发信仍保留该参数以兼容其它 EAS 服务器。

## P6 实测（2026-12-22）

- **触发变更（mark/delete）**：`Cmd=Sync`，`Collection` 子元素顺序 `SyncKey、CollectionId、DeletesAsMoves（0/1）、GetChanges=0、Commands`，无 Options；`Commands/Change{ServerId, ApplicationData{Email:Read=1|0}}` 或 `Commands/Delete{ServerId}`。非幂等不重试。
- **变更响应**：`Sync/Collections/Collection{SyncKey, CollectionId, Status=1, Responses{Change|Delete{ServerId, Status=1}}}`；逐项 Status=1 才是成功；`SyncKey` 可能不变。P3 普通同步解析只读 `Commands`，变更 ack 在 `Responses`，需单独解析。
- **MoveItems**：page 5 `MoveItems/Move{SrcMsgId, SrcFldId, DstFldId}`；响应 `MoveItems/Response{SrcMsgId, Status, DstMsgId}`，**Status==3 成功**（非 1）；`DstMsgId` 为目标文件夹前缀 + 原后缀（如 `1:xxx` → `5:xxx` / `1:xxx`）。
- **服务端 Move 不同步事件**：Move 后源文件夹普通 Sync 不回传 Delete 事件，Move 回 Inbox 后也不回传 Add 事件；因此客户端成功后必须本地 relocate 消息行/更新 ServerId。目标文件夹 bootstrap/全量 Sync 能看到消息。
- **软删除 vs 永久删除**：`DeletesAsMoves=1` 把消息移入已删除文件夹（`4:<后缀>`），源文件夹后续普通 Sync 会下发 `Commands/Delete`；`DeletesAsMoves=0`（含在已删除文件夹中删除）为永久删除，之后两处都不再出现。
- **SyncKey 观察**：全量 bootstrap（SyncKey=0）后文件夹 key 回到 `1` → 后续页面 `101…`；本地较早的 key 会被服务器判为无效（`Status=3`），P3 的 invalid-key re-bootstrap 路径可自动恢复。变更请求返回失败（如 key 冲突/失效）时不得修改本地 DB。
- **主控验收**：mark read/unread、move Inbox→垃圾邮件→Inbox、软删→已删除、永久删除均通过服务器全量 Sync 回读确认（`Email.Read` / 所在文件夹）。

## P7 实测（2026-12-22）

- **搜索**：本地 SQLite `LIKE`（对 `%`、`_`、`\` 用 `ESCAPE '\'` 转义 + 参数绑定），大小写仅 ASCII 不敏感（SQLite 默认）；搜索 `subject`/`from`/`body_text` 跨文件夹，按 `received_at DESC, id DESC` 排序，结果带 `folder_server_id`/`folder_name`。
- **文件夹计数**：`folders` 的 `total`/`unread` 来自本地 DB（按 account + server_id 匹配的已同步消息），无 DB 不创建、计数为 0；不实时查服务器。
- **同步输出**：人读模式 stdout 为每文件夹摘要行（末尾附 `(X ms)` 总耗时），进度写 stderr（`!quiet && !json` 时）；`--quiet` 当前只作用于 `sync`；`--quiet --json` 仍输出合法 JSON、stderr 为空。
- **`sync --all`**：遍历邮件类型文件夹（2,3,4,5,12 等），跳过非邮件类型；每文件夹独立 key/分页。
- **增量行为**：`Change` 只更新变化字段、`Delete` 删除源行并靠 FK 级联删附件；重复/不存在 Delete 幂等；失效 key 自动 re-bootstrap 一次。
- **主控验收**：folders 计数与本地 SQLite 一致；search 字面量 `%` 仅命中真实含 `%` 的邮件；sync 正常/JSON/quiet/quiet+json/--all 行为均符合预期。

## P8a 实测（2026-12-22）

- **邮件形态**：加密邮件 `Body` 为空、附件 `smime.p7m`（DER enveloped-data，AES-256-CBC，78 个收件人）；签名邮件 `Body` 为提取后的纯文本、附件 `smime.p7s`（DER detached signedData）。真实 sync 214 封标记：93 encrypted / 19 signed / 102 普通。
- **签名验签**：EAS `Body` 不是原始签名 MIME 实体（可能缺 MIME 头/内容类型），用 `openssl cms -verify -content <Body>` 对 LF/CRLF/trim/GBK 等候选均验证失败；`read`/`smime show` 诚实返回 `verification_failed`，同时从 p7s 证书提取签名者摘要（正确对应真实签名人）。
- **钥匙串路径**：`security cms -D -i <p7m>` 使用 `$HOME/Library/Keychains` 登录钥匙串；隔离 HOME 测试时找不到钥匙串（失败快），正常 HOME 且钥匙串锁定时会等待授权弹窗。生产建议配置 `[smime] pfx_path` + 环境变量密码走 openssl 非交互后端。
- **真实钥匙串解密（2026-12-22，正常 HOME + 用户授权）**：`security cms -D` 成功解出真实 `smime.p7m`。`read 1 --json` exit 0，`status=decrypted`、`body_text` 3611 字符；`read 1` human 输出 S/MIME 状态行与正文；`smime show 1`/`smime show 1 --json` exit 0（JSON 顶层 `{message, smime, fetched, fetch_warning}`）。
- **真实加密+signed-inner**：抽查 `read 2/4/6/7/8/12` 全部 exit 0；`2/6/7/8/12` 解出内层 DER signedData → `decrypted_and_verified`，签名者摘要正确（`notify@example.com`、`bob@example.com`、`bob@example.com`），未配 `ca_file` 时 warning 标注未校验证书链；`4` 为普通 MIME → `decrypted`。最大件 `id=12`（附件 13.5MB）约 17.9s。
- **warning 重复 bug（已修复 `9d686e5`）**：真实 `decrypted_and_verified` 输出中 `certificate chain was not verified (no [smime] ca_file configured)` 被拼接两次；根因是 `inspect_decrypted_payload` 把 `verify.warning` 同时复制到 `InspectedPayload.warning`，`handle_encrypted` 又 `combine_warning` 追加一次。修复后 `InspectedPayload.warning` 仅承载 payload 解析 warning，验签 warning 只由 `verify.warning` 持有；新增 4 个回归测试。
- **真实签名邮件**：`read 3 --json` 仍返回 `verification_failed`（EAS `Body` 非原始签名 MIME 实体），同时展示正文与签名者摘要（`dave@example.com`），不冒充 valid。
- **pfx 后端**：`openssl pkcs12` 默认失败时回退 `-legacy`（旧 PBE 算法兼容）；`openssl cms -decrypt -binary` 保持字节原样；密码只经 `env:` + 环境变量传递，不进入 argv/日志/DB。
- **临时文件与安全**：解密用临时目录 0700 / 文件 0600，成功失败均清理；不把解密明文写回 `message.body_text`、不改 `local_path`。

## P8b 实测（2026-12-22）

- **ResolveRecipients 实测**：page 10 请求每个地址一个 `<To>`；Options `CertificateRetrieval=1` + `MaxCertificates`；响应每个地址 `Response{To, Status, Recipient{...Certificates{Certificate(base64 DER)}}}`；外部地址无 Response。真实 GAL 返回公司证书（EXAMPLE-CA 签发），指纹/有效期解析正确。
- **certs 命令**：默认缓存优先（命中不发请求）→ 未命中一次 GAL 查询 → 写 `cert_cache(source='gal')`；`--refresh` 绕缓存重查；缺证书地址 exit 1 并在 stderr/JSON error 中给出原因。`subject` 输出为 openssl RFC2253 转义 UTF-8（如 `CN=\E5\BC\A0...`），可读性一般（P9 可考虑 `-nameopt utf8` 展示）。
- **send --encrypt 实测**：收件人集合 = To + Cc + Bcc + 自己（去重），对全部收件人取证书；缺任一证书则 exit 1 不发送。真实给自己发加密信：SendMail 200，回取 `smime.p7m` 813B、AES-128-CBC、收件人 serial 与本人证书一致。
- **send --sign 实测**：用临时合成 pfx（`--pfx` + `EAS_PFX_PASSWORD` env）发给自己，服务器接受外层 `application/pkcs7-mime; smime-type=signed-data`；回取 `smime.p7s` 1767B，`openssl cms -verify -inform DER -noverify` 验证成功且恢复原始 MIME（CRLF）。pfx 密码仅经环境变量/`env:` 传递。
- **外层 MIME 与 Bcc**：Bcc 地址写入提交给服务器的外层 MIME 头（服务器投递剥离），用户可见输出（dry-run/JSON）仅显示数量；DKIM/网关会看到外层 Bcc 属于 EAS raw SendMail 的固有限制。
- **真实公司 pfx 组合联调（2026-12-22 已完成）**：`eas-cli send --to alice@example.com --sign --encrypt --pfx ~/path/to/identity.pfx --pfx-pass-stdin --json` exit 0，`mode=sign_encrypt`，`sent=true`；`sync -f 收件箱` adds=1，回取消息 `smime=encrypted`、`smime.p7m` 4542B；`read <id> --json` 经钥匙串解密后 `status=decrypted_and_verified`，签名者 `CN=张三, emailAddress=alice@example.com`（issuer EXAMPLE-CA），解密正文 103 字符（CRLF 归一化后与发送正文一致），未配 `ca_file` 时 warning 标注未校验证书链。
- **CA 链验证**：从真实 pfx 用 `openssl pkcs12 -cacerts -nokeys` 提取 EXAMPLE-CA 公共证书到 0600 临时文件，临时配置 `[smime] ca_file` 后重跑 `read <id> --json`：仍为 `decrypted_and_verified`，warning 消失，证书链校验通过。
- **清理与凭据**：pfx 密码只经 `--pfx-pass-stdin` stdin 传给子进程，未进入 argv/文件/日志/DB；测试信 `delete <id> --permanent --json` 返回 `item_status=1`，本地 DB 与邮箱均无残留（`sync` adds=0）；临时 CA/config/输出已删除。Apple Mail GUI 打开未单独执行。

## P11a 草稿实测（2026-12-23）

测试脚本（仅本地 scratch，不入库）：`<local-spike-dir>/spike8_draft.py`、`spike8_probe.py`、`spike8_mime.py`、`spike8_change.py`、`spike8_change2.py`、`spike8_incr.py`。所有测试项使用合成前缀 `EAS-SPIKE-P11A-*`，测试后全部清理（草稿箱恢复基线 7 封、收件箱/已删除无前缀残留）。

- **文件夹**：Drafts `id=2`（type=3）、Inbox `id=1`（type=2）、Trash `id=4`（type=4）。
- **Drafts Sync 过滤**：同一账号草稿箱共 7 封（DateReceived 2025-03-22 ～ 2026-12-08，其中 1 封带附件）。`FilterType=0` 返回 7 封；`FilterType=6` 只返回 2 封（2026-10-14 ～ 2026-12-08）。→ 草稿箱同步必须 `FilterType=0`。
- **SyncKey**：`SyncKey=0` bootstrap 返回新 key（如 `1`）；带 key 同步推进（如 `101`→`102`）。`Sync Add/Delete` 响应返回当前 key（常与请求相同）；`Collection/Status=3` 失效 key 返回 `SyncKey=0`、`Responses` 为空，内容不变（不得重放 Add）。
- **Add 的字段 vs MIME**：
  - `Commands/Add` 的 `ApplicationData` 里只发 `Email:Subject/To/Cc` + `AirSyncBase.Body{Type=1|2, Data}`：响应 `Responses/Add{ServerId, Status=1}`，但 Sync 读回只有 `DateReceived/MessageClass=IPM.Note/Read=1/Importance=1/Body.Type`（EstSize=0、Data 为空），Subject/To/Cc/正文全丢；无 Body 时逐项 `Status=5`、无 ServerId。
  - 只发 `AirSyncBase.Body{Type=4, Data=<完整 RFC822 MIME，CRLF>}`（可带 `ClientId`）：服务器解析 MIME，Sync 读回 `Email.Subject/To/Cc/From/DateReceived/Importance/Read/MessageClass`、`AirSyncBase.Body`、附件；`Responses/Add` 回显 `ClientId` + `ServerId` + `Status=1`。→ **草稿创建必须用 Body.Type=4 MIME**。
  - 行为细节：允许无 To/Cc、空 Subject、无 From（无 From 时 Sync 不返回 From）；To 多地址在 Sync 里合并为单个逗号分隔串（如 `a,b`）；草稿 `Read` 默认 1；`MessageClass=IPM.Note`；`DateReceived` 为创建时间；MIME 中的 `Bcc` 头被 Add 接受（Status=1），但 Sync 响应不含 Bcc（raw ApplicationData 也无 Bcc token），不可往返。
- **增量 Sync**：Add 后用响应中的 key 做增量 Sync，新草稿作为 `Commands.Add` 返回（占一页，key 递增）；Delete 后用新 key 做增量 Sync 不返回 Delete 事件（本地需直接删行）。
- **正文类型与 Fetch**：
  - HTML 草稿：Sync（BodyPreference Type=1）返回转换后的纯文本（`<b>html</b>` → `hello html draft`）；`ItemOperations Fetch` Type=1 返回纯文本，Type=2 返回原始 HTML。
  - 纯文本草稿：Fetch Type=2 仍返回原文（不包 HTML）。
  - Sync（BodyPreference Type=2）对 HTML 与纯文本草稿都返回 `Body.Type=2`（纯文本 Data 仍是原文），**不能**用 Sync 的 Body.Type 判定原生 HTML；需本地记录或比较 Fetch Type=1/2 内容。
  - 长正文：20000 字符 MIME 草稿在 Sync（TruncationSize=8000）返回 `Truncated=1`、`EstimatedDataSize=20000`、Data 7999 字符；`ItemOperations Fetch` Type=1（TruncationSize=50000）返回完整 20000 字符（尾部标记一致）。
- **附件**：MIME `multipart/mixed` 草稿 Add 成功；Sync 返回 `AirSyncBase.Attachments/Attachment{DisplayName, FileReference, EstimatedDataSize, Method=1, IsInline=0}`；`ItemOperations Fetch` by FileReference 取回字节与上传一致（EstSize 24 vs 实际 23 字节，与 P4 的 ±1 偏差一致）。
- **编辑（Sync Change）**：对草稿的 Subject/To/Cc/Body/附件修改均无效——试过字段式（仅 Subject、仅 Body Type=1、Subject+To+Body、含 From/Read/Importance 全字段）、MIME `Body.Type=4`、加 `ClientId`、省略 `DeletesAsMoves/GetChanges`：响应 item `Status=1`，但随后 bootstrap+全量 Sync 读回内容完全未变；只有 `Email.Read=0` 生效（读回 Read=0）。删除/新建均正常，所以编辑改用 **Add 新 MIME 草稿 + Delete 旧草稿**（实测新草稿内容正确、旧草稿消失）。
- **删除**：`Commands/Delete` `DeletesAsMoves=0` 永久删除（`Responses/Delete{ServerId, Status=1}`，bootstrap 全量 Sync 确认消失）；`DeletesAsMoves=1` 会从草稿箱消失并进入 Trash（ServerId `4:<后缀>`），在 Trash 中 `DeletesAsMoves=0` 可永久删除。
- **发送草稿流程**：Add MIME 草稿（To=自己）→ Sync 确认 → raw `SendMail`（`SaveInSentItems=1`）→ HTTP 200 空 body → Sync Delete 草稿（Status=1）→ 草稿箱无残留 → Inbox `FilterType=6` 同步命中测试信（From/To=自己、Subject 一致）→ Inbox `DeletesAsMoves=0` 永久删除。全程无独立 send-draft 命令。
- **HTML/正文表头细节**：MIME 用 `Content-Type: text/html` 时 Sync Type=1 给转换文本、Fetch Type=2 给原始 HTML；纯文本 MIME `Content-Type: text/plain`。
- **清理**：最终校验草稿箱回到基线 7 封、无 `EAS-SPIKE-P11A-*`；收件箱和已删除文件夹也无该前缀残留。

## P12 EML 原始 MIME 实测（2026-12-23）

目的：确认 EAS 12.0 能否直接取回完整原始 MIME，用于 `.eml` 导出。全部为只读 Fetch/Sync（未改任何邮件），脚本与响应在本地 scratch `~/scratch/2026-12-23-eml-probe/`（含真实邮件内容，**不入库**）。

- **ItemOperations Fetch 需要 `MIMESupport=2`**：
  - 请求 Options 同时带 `AirSyncBase:BodyPreference{Type=4, TruncationSize=10000000, AllOrNone=0}` 与 `AirSync:MIMESupport=2` → HTTP 200，响应 `Body.Type=4`，`Body.Data` 为完整原始 RFC822 MIME 文本（CRLF，WBXML `STR_I`）；`EstimatedDataSize` 与实际长度一致（样本 MIME 全为 ASCII，字符数==UTF-8 字节数；实现按字节校验）。
  - 只带 `BodyPreference Type=4`（无 `MIMESupport`）→ 静默回退 `Body.Type=1` 纯文本（加密信 `EstimatedDataSize=0`、Data 为空）；带 `MIMESupport=1`（普通/签名/加密信都试了）→ 同样回退 `Body.Type=1`（加密信 Data 为空）。**必须用 2**，且客户端要校验响应 Type=4。
  - Fetch 的 `TruncationSize` 与 `MIMETruncation` 被忽略：`TruncationSize=1000` 仍返回完整 217525 字符；`MIMETruncation=0/1` 同样完整；响应无 `Truncated` 字段。
- **字节保真注意**：探针用 Python WBXML 解码（UTF-8 严格解码），未覆盖非法 UTF-8 场景；仓库现有 `wbxml/reader.rs` 默认 `from_utf8_lossy`、`item_ops.rs` 对 `OPAQUE` 有损转换，P12b 需为导出加严格解码路径（见 DESIGN §4.3/§7.1）。
- **样本结果**（同一账号收件箱真实邮件）：
  | 样本 | Data 长度（字符；本批 ASCII 样本等于字节数） | 结构 | 验证 |
  | --- | --- | --- | --- |
  | 普通纯文本 | 217525 | `multipart/mixed`，含 Received/Date/From/To/Subject/Message-ID/MIME-Version | CRLF 完整 |
  | S/MIME 签名 | 169785 | `multipart/signed` + `smime.p7s` | 导出 `.eml` 后 `openssl cms -verify -inform SMIME -noverify` → **CMS Verification successful**（`-noverify` 只验证 CMS 签名完整性，不校验证书链）；全文件无孤立 LF（2342 个 CRLF） |
  | S/MIME 加密 | 483228 | `application/pkcs7-mime; ... base64` | 原始信封完整（未解密） |
  | 带附件 | 262075 | `multipart/related` | 结构完整 |
  - 最大加密样本 483228 字符（约 487KB 响应）仍完整返回；50MB 附件邮件未测。
  - 原始 MIME 中 `Subject` 已按 RFC 2047 编码（`=?UTF-8?B?...?=`），`From` 也有编码头；导出不需要重新编码。
- **Sync 路径（备选，不进 P12）**：
  - `Sync` Options 带 `MIMESupport=2` 且 `MIMETruncation` 省略或 `8` 时，`Commands/Add/ApplicationData/AirSyncBase.Body{Type=4}` 直接内联完整原始 MIME（278486 字符样本完整，无 `Truncated`）。
  - `MIMETruncation=0` → `Truncated=1`、无 Data；`MIMETruncation=6` → `Truncated=1`、Data 51199 字符。
  - 本次探针的 `SyncKey=0` 请求带特定 Options 组合（`FilterType=6`/`MIMESupport=2`/`MIMETruncation`/`BodyPreference Type=4`）时，WBXML 响应仅含顶层 `Sync/Status=5`、无 `Collection/Commands`（不是 HTTP 空 body，也无邮件数据）；不能泛化为「握手不能带 Options」——现有 Sync 初始同步带 Options（`MIMESupport=0`）正常，P12 不改 Sync。已有增量 key 只返回变化邮件，不适合导出旧信；因此 P12 用逐封 Fetch。
- **清理**：未创建/删除/修改任何服务器邮件；探针仅 Fetch/Sync（推进了 spike 设备的 SyncKey，无邮件变更）。

## P14a 回复线程头实测（2026-12-23）

目的：确认 EAS 12.0 能否取得回复所需的原邮件 `Message-ID`/`In-Reply-To`/`References`/`Reply-To`/`From`，以及按需 MIME Fetch 的成本。全部为只读 ItemOperations Fetch/Sync（未改任何邮件），探针脚本与响应仅在本地 scratch，真实邮件内容不入库。

- **Sync Email 字段不含线程头**：已验证字段列表没有 `Message-ID`/`In-Reply-To`/`References`；本地 schema 也没有这些字段。构造标准回复头必须按需取原始 MIME。
- **ItemOperations Fetch 可取到完整 MIME 头**：
  - 请求 `Options` 同时带 `AirSync:MIMESupport=2` 与 `AirSyncBase:BodyPreference{Type=4, TruncationSize, AllOrNone=0}` → `Response/Fetch/Properties/AirSyncBase:Body/Data` 返回完整 RFC822 MIME，包含 `Message-ID`/`In-Reply-To`/`References`/`Reply-To`/`From` 等头。
  - 只给 `BodyPreference Type=4` 但不带 `MIMESupport=2` → 服务器退回纯文本内容（不是 MIME）。
  - `TruncationSize` 对 MIME Fetch **不生效**：实测 1 / 1024 / 4096 / 50000 均返回完整 MIME（示例约 250KB，含附件/内联内容）。因此回复只在动作需要时按需 Fetch 单封并缓存 4 个线程头列，绝不能把 MIME 模式用于普通全量 `sync`。
  - 响应 `Body/Type=4`；`Data` 可能为 `STR_I` 文本或 `OPAQUE`，P14 按严格 UTF-8 处理（非法 UTF-8 报 `Protocol`；不复用旧正文 Fetch 的 `from_utf8_lossy`）。`Truncated=1` 不阻止读取开头头块，但必须能解析出头/正文分隔。
- **结论**：P14 采用按需单封 MIME Fetch + schema v4 缓存线程头；传输层加 64 MiB 限长响应读取（`post_limited`），不在普通 `sync` 启用 MIME 模式。
- **清理**：未创建/删除/修改任何服务器邮件；探针仅 Fetch/Sync（只读）。

## P11c 草稿功能真实环境验收（2026-12-23）

目的：用真实 EAS 12.0 账号验收 `eas-cli draft new/edit/send/delete` 全链条（自发自收）。使用 release 构建与既有账号配置，密码仅经环境变量传入、不写文件/日志；所有测试项（纯文本 `P11c-草稿测试-<ts>`/`P11c-草稿测试2-<ts>`、HTML `P11c-HTML-<ts>`、短正文 `待删草稿-P11c-<ts>`）的 subject 均使用 `P11c-*` / `待删草稿-P11c-*` 合成前缀。

- **基线**：草稿箱（server_id=2，type=3）7 封，记录 server_id 集合；Inbox、Sent 存在既有邮件；Trash total=0。
- **新建（纯文本）**：`draft new --to <自己> --subject "P11c-草稿测试-<ts>" --body "draft body <ts>"` → exit 0，`body_is_html=false`；`sync -f 草稿箱` + `list` 命中 1 封（Subject/server_id 一致）；`read --id <server_id>` 正文与写入一致。
- **替换式编辑**：`draft edit <server_id> --id --subject "P11c-草稿测试2-<ts>" --body "edited body <ts>"` → exit 0，`old_draft_deleted=true`，新 `server_id` 与旧不同、`body_is_html=false`；sync/list 确认旧草稿消失、新草稿存在，`read` 正文为 edited body。
- **发送**：`draft send <new_server_id> --id` → exit 0，`sent=true, draft_deleted=true, local_removed=true`；sync 后草稿箱回到 7 封；sync 收件箱收到测试信（From/To=自己，Subject/正文一致）；`delete <server_id> --id --permanent` 后 sync 收件箱测试信消失；Sent 列表无测试信、Trash total=0。
- **HTML 草稿**：`draft new --html --subject "P11c-HTML-<ts>" --body "<p>Hello <b>HTML</b> draft <ts></p>"` → `body_is_html=true`；sync + `read --id <server_id> --html` → `body_is_html=true`、`html_state=full`、`body_html` 与写入 HTML 一致；`draft delete <server_id> --id` → `deleted=true, local_removed=true, permanent=true`，sync 后草稿箱 7 封且测试草稿消失。
- **短正文删除**：`draft new --body "x" --subject "待删草稿-P11c-<ts>"` → `body_is_html=false`；`draft delete --id` 永久删除，不进已删除（Trash total=0）。
- **清理与最终校验**：sync 后草稿箱 7 封且 server_id 集合与基线一致；sync 后 Drafts/Inbox/Sent/Trash 列表均无测试残留，Trash total=0；由于所有测试 subject（含 HTML `P11c-HTML-<ts>`）均带 `P11c`/`待删草稿-P11c` 前缀，辅助执行本地 `search P11c` 亦为 0 条。测试脚本/中间输出仅在本地 `/tmp`，不入库。
- **帮助/文档一致性**：`draft new/edit/send/delete --help` 与 `skills/eas-cli/SKILL.md`、`skills/eas-cli/references/commands.md` 对照一致（new/edit 无 `--bcc`；send 含 `--bcc/--sign/--encrypt/--pfx/--pfx-pass-stdin/--dry-run`；delete 含 `--local`）；离线解析测试覆盖选项规则与连字符值。
- **未执行**：可选 `--sign/--encrypt` 真实验收未执行（当前环境未配置 S/MIME 身份）；S/MIME 草稿拒绝编辑/发送与发送管线由既有离线测试覆盖。

## P11 Windows 兼容验收（2026-12-24）

目的：在 4090-1wt（Windows 11 Pro，Rust 1.98.1 MSVC，离线 vendor）上验证 P11 草稿功能与当前 main `0c7529b` 的 Windows 兼容性。`EAS_PASSWORD` 仅经 stdin 注入脚本，不写文件/日志；所有测试 subject 使用 `P11win-*` 合成前缀。

- **离线**：`cargo fmt --all -- --check`、`cargo build --offline --locked`、`cargo test --offline --locked`（838 单元 + 25 CLI）、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --release --offline --locked` 全绿；`target\debug\eas-cli.exe version --json` 与 `draft --help` 正常。
- **创建/编辑/删除（含 Windows 路径附件）**：`draft new` 带 `%TEMP%` 绝对路径附件 → 回读 Subject/正文/附件一致（attachments=1）；`draft edit` 替换式编辑 → `old_draft_deleted=true`、新 id、附件保留；`draft delete` → `deleted=true, local_removed=true`；同步后草稿消失。
- **HTML**：`draft new --html` → sync + `read --html` → `body_is_html=true`、`html_state=full`、`body_html` 与写入完全一致；`draft delete` 永久删除。
- **发送**：`draft send` → `sent=true, draft_deleted=true, local_removed=true`；sync 收件箱命中测试信 1 封，`delete --id --permanent` 后 sync 后 `search P11win` 为空、Trash 0。
- **共用修复**：Windows debug 主线程栈溢出、测试夹具 Unix 路径与 `smime_windows` 测试函数 cfg 已由 `fe1dc74` 修复；P11 草稿生产代码无额外平台改动。

## P14c 回复功能真实环境验收（2026-12-24）

目的：用真实 EAS 12.0 账号验收 P14b 回复链路（仅自发自收）。使用 release 构建与既有账号配置，账号密码仅经 `EAS_PASSWORD` 环境变量传入，不写文件/日志；所有测试邮件主题使用合成前缀 `P14c-*`，测试脚本与原始 MIME 仅存本地 scratch，不入库。测试前基线：草稿箱 8 封（记录 server_id 集合）、Inbox 3342、Sent 147、Trash 0。

- **`reply --dry-run`（未缓存线程头）**：选本地收件箱一封非自身发件人的既有邮件（本地 id 3655，已有缓存正文），`reply 3655 --id --dry-run --json` 与 `--html` 均 exit 0；Subject 自动加 `Re:`，`to` 由本地 From 推导，`threading_unavailable=true` 且 warning 说明线程头未缓存、dry-run 不 Fetch；输出含 7 个回复字段、正确的 `mime_bytes`/纯文本与 HTML 头摘要；未联网 Fetch、未写缓存列（库内 `internet_message_id` 仍为 NULL）。
- **`reply --dry-run`（已缓存线程头）**：对后续已缓存线程头的自发测试邮件执行 `reply 3656 --id --bcc <自身> --dry-run --json`，exit 0，`threading_unavailable=false`、无 warning，`original_message_id`/`in_reply_to`/`references` 均从缓存返回；`reply` 自身发件人无自动收件人时按预期拒绝（显式 Bcc 仅用于 dry-run 元数据核对）。
- **自发送原邮件 + `send --reply-to`**：`send --to <自身> --subject "P14c-原邮件-<ts>"` exit 0；sync 后本地 id 3656，`export --id` 得原邮件 Message-ID `<orig-mid>`，原邮件无 In-Reply-To/References/Reply-To。`send --reply-to 3656 --to <自身> --body ...` exit 0，输出固定 7 项：`original_message_id=<orig-mid>`、`in_reply_to=<orig-mid>`、`references=[<orig-mid>]`、`threading_unavailable=false`、`warnings=[]`、Subject `Re: ...`；原邮件 4 列线程头已缓存。sync 收件箱后 `export --id` 读回收到的回复原始 MIME：`In-Reply-To` 与原邮件 Message-ID 完全一致，`References` 解析为 `[<orig-mid>]`，符合 §7.3 算法。
- **先有 References 的回复链**：对刚收到的回复（本地 id 3657，其 Message-ID `<r1-mid>`，References `[<orig-mid>]`）执行 `send --reply-to 3657 --to <自身> --body ...`，exit 0；sync 后 export 读回：`In-Reply-To=<r1-mid>`，`References=[<orig-mid>, <r1-mid>]`，验证“原 References 非空时优先原 References 再追加原 Message-ID”分支。
- **`draft new --reply-to` → `draft edit` → `draft send`**：
  - `draft new --reply-to 3656 --to <自身> --subject "P14c-草稿-<ts>" --body ...` exit 0，输出含 `reply_to_id=3656`、`original_message_id=<orig-mid>`、`in_reply_to=<orig-mid>`、`references=[<orig-mid>]`、`warnings=[]`；`export --id` 读回草稿 MIME 的 `In-Reply-To`/`References` 与预期一致。
  - `draft edit <server_id> --id --subject ...edit --body ...` exit 0，`old_draft_deleted=true`，新 `server_id`；export 读回新草稿 MIME 仍保留 `In-Reply-To`/`References`。
  - `draft send <id> --id` exit 0，`sent=true`、`draft_deleted=true`、`local_removed=true`，输出 `in_reply_to`/`references` 仍正确；sync 收件箱后 export 读回收到的邮件 MIME：`In-Reply-To=<orig-mid>`、`References=[<orig-mid>]`，Subject/正文为编辑后内容。
- **S/MIME 签名（`--sign`）**：在本地 scratch 生成临时合成自签 pfx（CN=P14c Test Signer），密码仅经 `--pfx-pass-stdin` stdin 传入；`send --reply-to 3656 --to <自身> --body ... --sign --pfx ... --pfx-pass-stdin` exit 0，`mode=sign`；sync 后 export 外层 `application/pkcs7-mime; smime-type="signed-data"`，外层头含正确 `In-Reply-To`/`References`；`openssl cms -verify -noverify` 解出的内层 MIME 头同样含正确 `In-Reply-To`/`References`；`smime show --json` 返回 `kind=signed,status=verified,backend=openssl`，warning 为无 `ca_file` 未校验证书链（预期）。
- **S/MIME 加密（`--encrypt`）**：`send --reply-to 3656 --to <自身> --body ... --encrypt` exit 0，`mode=encrypt`；sync 后 export 外层 `application/pkcs7-mime; smime-type="enveloped-data"`，外层头含正确 `In-Reply-To`/`References`；`smime show --json` 经 `security_cms` 解密成功（`status=decrypted`）；取出 p7m 载荷以 `security cms -D` 解密后内层 MIME 头含正确 `In-Reply-To`/`References`，正文为测试正文。
- **`reply` 真发未执行**：用户未提供第二个自有测试地址，按任务书接受 `reply` 发送路径由离线 mock 测试覆盖（与 `send --reply-to` 共用发送管线）；真实环境对 `reply` 仅执行 `--dry-run` 元数据验收。
- **清理与最终校验**：6 封收件箱测试邮件（原邮件、回复、草稿发送邮件、签名邮件、加密邮件等）逐封 `delete <server_id> --id --permanent` 均 exit 0、`item_status=1`；sync Inbox/Drafts/Sent/Trash 后，四者 `search P14c` 均为 0，本地库 `subject like '%P14c%'` 为 0；草稿箱 8 封且 server_id 集合与基线一致，Trash 0；Inbox 收尾 3343（测试期间有一封与测试无关的新邮件到达，未查看/未改动），Sent 147。临时合成 pfx/key/cert 与中间脚本输出仅存本地 scratch 并在结束后删除。

## P13a EML 导入协议 spike（2026-12-24）

目的：评估 EML 导入两种形态（`draft import` 草稿 Add / `send --eml` raw SendMail）的服务器行为与风险。仅使用合成 `.eml`/合成自签证书、只向当前账号自身发信；测试前缀 `EAS-SPIKE-P13-20261224-0925`；密码仅经环境变量传入脚本，不写文件/日志；CLI 测试使用临时 HOME/临时配置与既有 DB 副本，原 DB 未改动（mtime/大小保持不变）。样本：普通带附件 794B、HTML 373B、含 From 不一致/Cc/Bcc canary/固定 Date/Message-ID 447B、S/MIME 签名（`multipart/signed`，3171B）、S/MIME 加密（`application/pkcs7-mime` enveloped-data，1777B）、20MiB 附件（28,698,613B）等；样本原始 MIME 均为 ASCII/UTF-8，CRLF 行尾。

- **草稿形态（Sync Add `Body.Type=4, Data=<raw MIME>`）**：
  - 6 个样本 Add 均 HTTP 200、`Responses/Add Status=1`、分配 ServerId；普通 Sync 读回可见 Subject/From/To/Cc/DateReceived/MessageClass 与附件清单（签名样本含 `smime.p7s`，加密样本含 `smime.p7m` 且正文为空）。`headers` 样本的 Sync 不返回 Bcc（Bcc canary 仅在 raw MIME 中）；`DateReceived` 反映原 Date（`2030-01-01T00:00:00.000Z`）。
  - 对新建草稿执行 P12 `Body.Type=4 + MIMESupport=2` Fetch：6 个样本（含 20MiB 附件）返回原始 MIME 均与输入**逐字节相等**（大小 794/373/447/3171/1777/28,698,613B，SHA-256 一致）；未观察到服务器剥离或改写。
  - 签名样本：raw Fetch 顶层为 `multipart/signed`，`openssl cms -verify -inform SMIME -noverify` 通过（`cms_integrity_ok=true`），显式合成根校验通过（`chain_trusted=true`）；附件与 `smime.p7s` 部件大小/内容一致。
  - 加密样本：raw Fetch 顶层 `application/pkcs7-mime`、`smime-type=enveloped-data`，`openssl cms -cmsout -print` 识别 `pkcs7-envelopedData`，用合成 leaf 私钥 `cms -decrypt` 成功且解密内层与原始一致（570B，`inner_equal=true`）。
  - 大样本：20MiB 附件（`p13-large-20m.bin`，Sync 附件大小 20971521）Add/Fetch 均成功，raw Fetch 字节数 28,698,613；未测到草稿大小上限。
  - 普通 Sync 与 raw Fetch 对字段可见性：Bcc 仅 Sync 不可见；其余样本头（From/To/Cc/Subject/Date/Message-ID/Content-Type）raw Fetch 均逐项一致；未出现两条路径均不可见的字段。
  - 草稿 Delete：6 次均 HTTP 200、`Status=1`；之后 Drafts sync 无测试前缀残留，基线 8 封不变。
- **P11 `draft edit`/`draft send` 对导入草稿的影响（真实 CLI，临时 DB）**：
  - signed/encrypted：`draft edit` 与 `draft send` 均 exit 1，错误为 `draft <id> appears to be S/MIME signed or encrypted; ... not supported for S/MIME drafts`；草稿保留、raw Fetch 原字节不变；`draft send` 未产生收件箱邮件。
  - plain 带附件：`draft edit --subject ...-edited` exit 0，`old_draft_deleted=true`，ServerId 变化；附件解码内容 SHA 与大小保留（34B）、To 保留、From 保持自身；但正文由 `text/plain`（30B）变为 `text/html`（32B，含 `<br>`），`body_is_html=true`；Date/Message-ID 重新生成，Content-Type 边界变化。直接 `draft send` 导入的 plain 草稿同样把正文变为 `text/html` + `<br>`，附件保留、Date/Message-ID 重新生成，收件箱回读内容与重建后一致。
  - HTML 导入草稿 `draft send`：exit 0，HTML 部件 64B 保持不变；From/To/Subject 保留，Date/Message-ID 重新生成。
  - headers 导入草稿 `draft edit`（含 From 不一致、Cc、Bcc canary）：exit 0；From 被改写为账号地址，To/Cc 保留，Bcc 头丢失（Sync 不返回 Bcc，重建后无 Bcc），正文变 HTML `<br>`，Date/Message-ID 重新生成；`draft send` 同差异（`bcc_count=0`，投递 MIME 无 Bcc）。
  - 大草稿：`draft edit` 20MiB 附件样本约 120.2s 后 exit 4（`Draft Sync Add ... timed out reading response`）；旧草稿仍在且 raw Fetch 字节不变；按非幂等要求未重试，随后 sync 核查无新草稿/残留。
  - 误判原因直接探针：对导入 plain 草稿执行 ItemOperations Fetch，`Body.Type=1` 返回 `EAS P13 synthetic plain body\r\n`（30B），`Body.Type=2` 返回 `EAS P13 synthetic plain body<br>`（32B）；两者不同触发 P11 外部草稿 HTML 判定，导致纯文本被当 HTML 重建。
- **直接发信形态（raw `SendMail`, `Content-Type: message/rfc822`）**：
  - 所有样本 SendMail 返回 HTTP 200（响应体 0B）；sync 收件箱后按主题命中并 P12 raw Fetch 比对。`plain_att`（794→1216B）、`html`（373→795B）、`send_headers`（445→873B）、`signed`（3171→3591B）、`encrypted`（1777→2194B）、`large2` 20MiB（28,698,616→28,699,037B）均送回自身；字节差来自服务器新增 `Received`/消息头与 Message-ID 改写。`SaveInSentItems=1` 时 Sent 计数保持 147，未观察到 Sent 新增。
  - 头处理：From 原样保留（含与认证账号不一致的合成显示名/地址；服务器另加 `Sender: <账号自身地址>`）；To/Cc/Subject/Date/MIME 头保留；*提供 Date 时原值保留*（`2030-01-01`），缺失 Date 时补服务器当前时间（`Thu, 24 Dec 2026 09:36:28 +0800`）；**Message-ID 总被改写**为服务器 Coremail 形式；Bcc 头在投递 MIME 与 Sync 行中均不存在（被剥离）。
  - 签名样本：顶层仍 `multipart/signed`，正文/附件/`smime.p7s` 部件大小一致，`cms_integrity_ok=true`、`chain_trusted=true`（合成根）；外层 From/To/Cc/Subject/Date 保留，Message-ID 改写；外层头不在 CMS 保护范围。
  - 加密样本：顶层 `application/pkcs7-mime; smime-type=enveloped-data`，`pkcs7-envelopedData` 识别成功，合成 leaf 解密成功且内层一致（570B，`inner_equal=true`）；外壳头同上，Message-ID 改写。
  - 20MiB 附件：原始 MIME 约 28.7MB 经 raw SendMail 成功（单次约 105–128s）；送达后 raw Fetch 顶层头 From/To/Cc/Subject/Date/Content-Type 逐项一致、Message-ID 改写、正文与附件部件大小/SHA 完全一致，附件 20,971,520B；未测到上限。另一次相同原始 Message-ID 的重发 HTTP 200 但 180s 内未送达；`send_headers` 同内容重发同 Message-ID 也 HTTP 200 未送达，而更换 Message-ID 后立即送达（疑似服务器按原始 Message-ID 去重；未定位机制）。
  - DKIM/自定义头：`dkim_nodate` 样本（无 Date/Message-ID，带 `DKIM-Signature`、`X-P13-Custom`）送达后原 `DKIM-Signature` 与 `X-P13-Custom` 值保留；服务器补 `Sender`、Date、Message-ID 与 `Received`；因 Message-ID/Sender 变化，不能假定原 DKIM 签名仍有效（测试用合成 DKIM 头，未做 DKIM 验签）。
  - 收件人来源：SendMail 请求无任何收件人参数，实际投递按 MIME 头进行；本次 To/Cc/Bcc 均为同一自身地址，无法验证 Bcc 独立送达/去重行为。
- **Bcc 独立性与安全/隐私**：单账号环境无第二个可控自有地址/别名，**Bcc 独立性未验证**，且不向外部地址发信；可确认的仅为草稿 Sync 不返回 Bcc（raw Fetch 保留）、raw SendMail 投递 MIME 剥离 Bcc 头、P11 draft send 重建时丢失 Bcc。From 不一致未被服务器拒绝，而是保留 From + 补 `Sender`（存在被用于伪造显示名的风险）；服务器改写 Message-ID 与原 DKIM 头保留需在客户端展示/合规层面提示。
- **清理与最终校验**：所有测试草稿与测试邮件均逐封删除（草稿 `draft delete --id`、邮件 `delete --id --permanent`），每轮及收尾 sync Inbox/Drafts/Sent/Trash 后无测试前缀残留；四文件夹计数回到基线（Inbox 3343、Drafts 8、Sent 147、Trash 0）；草稿箱 8 封 server_id 与基线一致；原始 DB 未改动（mtime/大小不变）。临时 HOME/DB 副本、合成 root/leaf 密钥、样本与日志仅存本地 scratch 并在结束后清理/删除（合成密钥不入库/响应日志不提交）。
- **当时决策（2026-12-24，spike 后）**：暂不实现 EML 导入（不立项 13b/13c；不提供 `draft import` / `send --eml`），保留 P12 只读导出。理由：草稿导入字节保真但 P11 edit/send 对纯文本/Bcc/S/MIME 不安全且大草稿超时；raw SendMail 虽透传 MIME 实体/签名/加密，但 Message-ID 改写、From/Sender 与 DKIM 风险、重复 Message-ID 疑似静默不送达、Bcc 独立性未验证、大文件耗时与 HTTP 200 无送达确认均未解决。
- **决策更新（2026-12-24）**：用户需要导入 EML 验证实际发出信件的格式兼容性，故重启 P13，实现 13b/13c 的 `draft import` 与 `send --eml`。新增统一强制 From 校验：顶层 From 与当前登录账号不符（含缺失/多个/非法）默认明确拒绝，显式 `--fix-from` 接受建议修正时仅重写 From 并保留其余字节；已知服务器行为以 warning/文档提示，P11 对导入草稿的编辑/发送限制保持并在输出提示。详见 DESIGN.md §7.2 与 PLAN.md P13。

## P13b/P13c EML 导入实现与验收（2026-12-24）

**13b 离线实现**：新增 `src/eml_import.rs`（共享原始 EML 读取/校验、顶层 From 解析与 `--fix-from`、收件人提取、主题/Bcc 元数据、MIME 附件枚举、脱敏词生成），`cli.rs` 增加 `draft import <FILE> [--fix-from]` 与 `send --eml <FILE> [--fix-from] [--dry-run] [--no-save-sent]`，`service/draft.rs` 接入 `Sync Add Body.Type=4` 草稿创建与导入保护，`service/send.rs` 接入 raw `SendMail` 单次发送；`store/mod.rs`/`service/read.rs`/`service/reply.rs` 在同步/读信/回复回填中保留导入草稿持久 sentinel `body_state=import-incomplete`。经 7 轮 Codex 独立审查（blocker/should-fix/nit 均清零）后合并 `main`（merge commit `3774ef7`）；合并后离线验证：`cargo fmt --all -- --check` 通过、`cargo test --offline --locked` 989 passed、`cargo clippy --offline --locked --all-targets -- -D warnings` 无警告、`cargo build --offline --locked` 通过（仅既有 Cargo manifest `terminal_size` unused dependency 提示）。

**13c 联网验收**（临时 HOME/DB 副本，配置复制、Keychains symlink；凭据仅经 `EAS_PASSWORD` 环境变量注入，不打印不落盘；只向当前账号自身发信；原 DB mtime/大小验收前后不变）：

- **前缀 `EAS-P13B-LIVE-20261224-123821`**：
  - `draft import` From 不一致/缺失：均 exit 1、stdout 空；stderr 明确给出不匹配/缺失、当前账号与 `--fix-from` 建议（`invalid input: top-level From ... does not match the current account ...; pass --fix-from ...`）。
  - `draft import --fix-from`：成功，`from_corrected=true`、`from_original=<不匹配的合成地址>`、`from_final=<当前账号>`、689B；raw `export` 与「仅 From 改写」预期**逐字节相等**（689B）。
  - 导入草稿持久保护：`draft edit` 与 `draft send` 均 exit 1，错误提示导入草稿不能使用 `draft edit`/`draft send`、改用 `send --eml`/`export`/其它客户端，且 `sync` 不会解除保护。
  - From 匹配导入：成功，`from_corrected=false`，raw `export` 与输入**逐字节相等**（695B）。
  - `send --eml --dry-run`（From 匹配）：`sent=false`、`dry_run=true`、`from_corrected=false`、附件 `["hello.txt"]`、`bcc_count=0`，无副作用。
  - `send --eml` From 不一致：exit 1、stdout 空、stderr 含 `--fix-from` 建议；未调用 SendMail。
  - `send --eml --fix-from` 自发自收：`sent=true`、`from_corrected=true`、`from_original`/`from_final` 正确、`bcc_count=1`、附件 `["hello.txt"]`；收件箱回读 raw MIME 1119B，`From: <当前账号>` 存在、原 `other-...` From 不存在、正文保留、附件 base64 保留、`Bcc` 头不存在；发送 stderr 空，输出不含正文/Bcc 地址。
- **前缀 `EAS-P13B-EXTRA-20261224-124023`**：
  - From 多个（2 个 From 头）：`draft import` 与 `send --eml --dry-run` 均 exit 1、stdout 空，stderr 报 `multiple top-level From headers (2)` 并给出检测值与 `--fix-from` 建议。
  - 合成 `multipart/signed`（合成自签证书）From 不一致：`draft import --fix-from` 成功，raw `export` 与预期修正字节**逐字节相等**，`openssl smime -verify -inform SMIME -noverify` 验签成功（`signed body P13B`）。
  - 初版签名样本的子部件缺少自己的 MIME 头（非规范样本）：draft 字节仍保真，但 raw SendMail 回读时服务器重组了签名实体外 preamble/换行并给无头正文补了换行，导致 `openssl smime -verify` 失败；该非规范样本不作为通过依据。
- **前缀 `EAS-P13B-SIGNED-20261224-124110`**：
  - 规范 `multipart/signed`（被签内容带 `Content-Type`/`Content-Transfer-Encoding` 头）From 不一致，`send --eml --fix-from` 自发自收：回读 `From` 为当前账号、无其它 From；服务器仅重排签名实体外的 preamble/换行（如去空行、LF），被签内容保持不变，`openssl smime -verify -inform SMIME -noverify` 验签成功（`signed body P13B with headers`）。
- **Bcc/正文脱敏探针**：样本 `Bcc: HiddenBccName <own>` + 正文哨兵 `BODY_SECRET_P13B_MARKER`，`send --eml --dry-run` JSON 与 human 均 exit 0，输出不含 `HiddenBccName` 与正文哨兵；JSON `bcc_count=1`、headers 中 Bcc 为 `(1 recipients)`，human 为 `Bcc: (1 recipients)`。
- **清理与基线**：每轮/收尾 `sync` 并删除所有测试草稿与收件邮件（草稿 `draft delete --id`、邮件 `delete --id --permanent`）；测试前缀残留为空；最终计数 Inbox 3343 / Draft 8 / Sent 147 / Trash 0（与基线一致），真实 DB mtime/大小未变。临时样本、合成密钥、脚本与结果仅存 `~/scratch/2026-12-24-p13b-live/`，验收记录后删除。
- **仍限**：Bcc 独立性未验证（单账号无第二自有地址）；非 UTF-8 8bit MIME 不支持；不规范/无子部件头的签名 MIME 可能被服务器规范化而破坏验签（正常 S/MIME 客户端生成的规范 `multipart/signed` 验签通过）；服务器 Message-ID 改写、重复 Message-ID 静默丢弃、Bcc 投递剥离、DKIM 不保证有效、HTTP 200 无送达确认等 13a 已知行为仍按 warning/文档提示。

## P13 Windows 兼容验收（2026-12-24）

目的：在 4090-1wt（Windows 11 Pro，Rust 1.98.1 MSVC，离线 vendor）上验证 P13（`draft import` / `send --eml`）与当前 `main`（`e09f2bc`，含 P13b `3774ef7`）的 Windows 兼容性。凭据仅经 stdin 读入并注入子进程 `EAS_PASSWORD` 环境变量，不写文件/日志；仅向当前账号自身发信；测试前后启动临时配置/DB 副本，真实 Windows DB/配置 mtime/大小未变。

- **离线**：源码经 tar 传输到 4090-1wt，使用本机离线 vendor 构建。`cargo fmt --all -- --check` 通过；`cargo build --offline --locked` 通过；`cargo build --release --offline --locked` 通过（16.98s，`release\eas-cli.exe` 生成）；P13 单元测试 `cargo test --offline --locked eml_import` 20 passed，P13 CLI 集成测试 `send_eml_and_draft_import_validate_from_recipients_conflicts_and_dry_run` 1 passed。
  - 整仓 `cargo test --offline --locked`：945 passed / 26 failed；失败全部集中在既有 P15 Windows 代码：`render::preview` 25 项（`private DACL verification failed for ...\preview`）与 `service::read_modes::tests::detached_fetch_reverifies_with_real_verify_signed_bytes_using_html_candidate` 1 项（`VerificationFailed` vs `Verified`）。本次未修改 P15 代码。
  - 整仓 `cargo clippy --offline --locked --all-targets -- -D warnings`：1 项既有 P15 Windows 警告（`src/render/preview.rs:2357` `needless_return`，`-D clippy::needless-return`）。
  - 全量 CLI 集成 `cargo test --offline --locked --test cli`：28 passed / 1 failed（`read_p15_human_agent_and_open_print_path_offline`，同 `private DACL verification failed`）。P13 相关测试无 Windows 失败。
- **真实联网验收**（前缀 `EAS-P13WIN-20261224-140434`；Windows 基线 Inbox 186 / Draft 8 / Sent 12 / Trash 0）：
  - `draft import` From 不符/缺失/多个（2 个 From 头）均 exit 1、stdout 空，stderr 含当前账号与 `--fix-from` 建议。
  - `draft import --fix-from`：成功，`from_corrected=true`、`from_original`/`from_final` 正确、672B；Windows 路径（含用户目录空格）下 raw `export -o` 与预期修正字节**逐字节一致**（672B）；`draft edit`/`draft send` 对导入草稿均 exit 1 并返回持久保护提示。
  - From 匹配导入：成功，`from_corrected=false`、678B，raw `export` 逐字节一致。
  - Bcc/正文脱敏：含 `Bcc: HiddenBccName <own>` 与正文哨兵 `BODY_SECRET_P13WIN_MARKER` 的 dry-run JSON/human 均 exit 0，输出不含 `HiddenBccName` 与正文哨兵；JSON `bcc_count=1`，human `Bcc: (1 recipients)`。
  - `send --eml` From 不符：exit 1、stdout 空、stderr 含建议；`send --eml --fix-from` 自发自收：`sent=true`、`from_corrected=true`、`bcc_count=1`、附件 `["hello.txt"]`，输出不含 Bcc 显示名/正文；收件箱回读 raw MIME 1106B：From 为当前账号、无其它 From、正文保留、附件 base64 保留、无 `Bcc` 头、无 `HiddenBccName`。
  - 清理：测试草稿/收件邮件逐封永久删除，sync 后前缀残留为空；计数恢复 Inbox 186 / Draft 8 / Sent 12 / Trash 0；真实 Windows DB/配置 mtime/大小未变；临时脚本、样本、结果目录与构建日志已删除。未使用交互式桌面会话。
- **结论**：P13 Windows 兼容验收通过（P13 功能、P13 测试与真实自发自收均通过）。验收当时整仓全量测试/clippy 中的失败项均为既有 P15 Windows 兼容问题；P15 由负责开发单独修复并验收（`609d9fa`），不属于 P13 验收范围。

## P15 Windows 兼容验收（2026-12-24）

目的：在 4090-1wt（Windows 11 Pro，Rust 1.98.1 MSVC，离线 vendor）上验证 P15 读信双模式与 `--open` 预览的 Windows 兼容性（当前 main `609d9fa`）。SSH 非交互会话无法访问 Credential Manager（Windows 1312），在线交互验证由用户在桌面会话执行；测试期间未把真实邮件内容或凭据写入仓库。

- **离线门禁**：当前 main `609d9fa` 源码经 tar 传输到 4090-1wt，使用本机离线 vendor 构建。Strawberry OpenSSL 的编译期 `OPENSSLDIR` 损坏，测试时设置 `OPENSSL_CONF=NUL`（环境绕过，非代码缺陷）。`cargo fmt --all -- --check`、`cargo clippy --offline --locked --all-targets -- -D warnings`、`cargo build --offline --locked`、`cargo build --release --offline --locked`、`cargo test --offline --locked`（单元 925 + CLI 28）全部通过；`eas-cli.exe --version`、`read --help` 正常。
- **修复的 Windows 兼容问题**（`609d9fa`）：
  - Windows 读取受保护 DACL 返回 `D:PAI(...)` 而期望 `D:P(...)`，导致预览目录 25 项失败；新增 `normalize_private_dacl_sddl` 规范化 `AI` 继承标志（仍要求 `P` 保护标志），并补 Windows 单测。
  - 私有临时文件句柄缺 `FILE_READ_ATTRIBUTES` 导致 `GetFileInformationByHandle` 拒绝访问；创建句柄补该访问权限。
  - 启动清理复核最终目录是否存在时，`open_windows_relative_nofollow` 带 `FILE_SYNCHRONOUS_IO_NONALERT` 但缺 `SYNCHRONIZE`，返回 `ERROR_INVALID_PARAMETER`；打开/查询访问补 `SYNCHRONIZE`。
  - Win32 `SetFileInformationByHandle(FileRenameInfo)` 拒绝非空 `RootDirectory`（`os error 87`）；相对根句柄重命名改用原生 `NtSetInformationFile(FileRenameInformation)`。
  - `detached_fetch_reverifies_with_real_verify_signed_bytes_using_html_candidate` 在 Windows 上因未配置 pfx 走原生证书库分支绕过注入的 openssl 命令而失败；测试内设置 `pfx_path` 强制走可注入命令路径（仅测试改动）。
- **真机离线/降级验证**（SSH 非交互，release exe）：
  - `read 6` 默认 human、`read 6 --agent`、`read 14 --agent`（S/MIME signed）均 exit 0；无凭据时 signed 输出 `status=unverified` 与 warning，JSON schema 字段完整。
  - `read 6 --open --print-path` 输出单行 `index.html` 绝对路径、exit 0；预览目录生成 `index.html`/`body.html`/`.eas-cli-preview.json`，marker 的 `account_hash`/`message_id`/`server_id_hash` 与目录一致；`icacls` 验证目录仅当前用户/SYSTEM/Administrators 且带 `(OI)(CI)` 继承、文件无继承；重复生成后无 `.tmp`/`.old` 残留。
  - `read 6 --open` 经 `ShellExecuteW` 成功拉起 Chrome 并输出 `opened: <index.html>`（SSH 会话中进程随后关闭）；HTML 缺失/凭据解析失败走降级路径 warning + exit 0。
- **交互桌面会话（用户执行）**：`read 6 --open`、`read 6 --open --allow-remote`、`read 6 --agent`、`read 14 --agent`、`read 6 --open --print-path` 完成。主控复核消息 6 预览产物：`body.html` 245173 B（在线 HTML 已 Fetch）、1 张 `data:image/` 内嵌图、0 个 `<script>`/`<iframe>`、CSP 仍存在；`index.html` 含 `sandbox=""` 的 `mail-body` iframe；预览目录 3 个文件、marker 一致、无 `.tmp`/`.old`。
- **限制**：Windows 本机 `CurrentUser\My` 证书库为空，S/MIME 加密邮件未在本机解密验收（由离线测试与 P10 原生证书库验收覆盖）；在线 S/MIME signed 验签输出未单独落盘。已清理：7 个本次拉起的 Chrome 进程、`eas-cli-p15*`/`p15-win-offline*`/tar 包/脚本/`win-p15-list.json` 与预览目录（含空 preview 根），原 `%USERPROFILE%\eas-cli` 未动；本地 `/tmp` 新建临时文件已删。
- **结论**：P15 的 Windows 离线门禁、预览目录 ACL/marker/清理、`--print-path`、`ShellExecuteW` 启动与交互桌面在线预览均通过；Windows 兼容修复已提交 `609d9fa`。

## P15 主控真实环境验收（2026-12-24，macOS）

目的：在 macOS 主 checkout（main `90b00b2`，`eas-cli 0.1.2`，本地已同步邮箱 + 真实在线 Fetch）验证 P15 的默认 human、`--agent`、`--open`、S/MIME 内层 MIME 与旧模式回归。凭据沿用本机系统凭据库，未写入文件/日志；测试期间未向仓库写入真实邮件内容或凭据。

- **样本**：
  - 普通 HTML + 表格：消息 3586（18 行、5 个合并 spans；另抽查 2214/38/459 表格与 3044 超宽卡片降级）、普通 HTML + 内嵌图：3650。
  - HTML-only：271（`body_text` 缺失、仅 HTML 内嵌图片）。
  - 纯文本：S/MIME 解密内层纯文本消息 1（仅 plain text，warning 提示无 HTML）；`body_text` 非空但 `html_state` 缺失的消息 3655/3647/3639 触发 Type=2 Fetch（3655 `html_state` missing→full、缓存 HTML 3543 B、exit 0）。服务端对抽样非 S/MIME 通知均返回 HTML，未找到非 S/MIME 的纯文本-only 样本。
  - S/MIME 加密：726（`decrypted_and_verified`，HTML + 2 张内嵌图 + 1 个普通内层附件）、3651（HTML + 表格 + 2 个普通内层 PDF）、2734（HTML + 内嵌图）、1（纯文本）；签名：5（detached，`verification_failed` + signer 信息，正文正常展示，exit 0）。另 2302（12.4 MiB p7m）Fetch 超时，输出 `unverified` + warning、exit 0（降级路径）。
- **默认 human**：邮件头/附件/S/MIME/警告与 `[内嵌图片: ...]` 占位完整；表格网格宽度 ≤100 列并保持 CJK 对齐，3044 超宽降级逐行卡片并提示 `--open`；PTY 下 18 个 ANSI 转义，`NO_COLOR=1` 为 0；HTML 内嵌图不联网取图。
- **`--agent`**：顶层字段与 `schema_version=1`/`body.format=eas-blocks-v1` 一致，`date` 为 RFC3339 UTC，表格 `headers/rows/spans` 正确，附件对象统一（`source=message`/`smime_inner`、`id`/`index`），`inline_images` 与独立 `smime` 投影（不含 `body_text`）正确；无 ANSI/原始 HTML/CSS 泄漏（引用纯文本中的 `<邮箱>` 属于正文文本）。
- **`--open`**：8 封样本均生成预览；marker 的 `account_hash`/`message_id`/`server_id_hash` 与目录一致，目录 0700/文件 0600，无 `.tmp`/`.old` 残留；`index.html` 含 `sandbox=""` 的 `mail-body` iframe，外壳/正文 CSP 完整，正文 0 个 `<script>`/`<iframe>`/`on*`/`javascript:`；3655 远程图片默认转 `data-eas-remote-src` 占位并提示，`--allow-remote` 后正文 CSP 为 `img-src data: https:`、仅 HTTPS 图片加载；726 内层光栅图写 `attachment-1.png` 并可点击，普通内层附件与未通过三校验项写 `attachment-*.bin` 无链接，3651 内层 PDF 写 `.bin` 无链接；Chrome headless 截图确认 726/3586/3650 排版与内嵌图显示、Safari 打开预览 URL 成功；默认启动输出 `opened: <绝对路径>`，`PATH` 缺少 `open` 时输出 `preview: <路径>` + warning、exit 0；持锁 30s 超时输出错误、exit 1；`--fetch` 对 encrypted/detached/普通 HTML 均 exit 0。
- **旧模式与兼容矩阵**：`--html` 保留头+原始 HTML，`--json`/`--html --json` 保留旧字段（含 `body_text`/`body_html`/`smime.body_text`）；`--agent`/`--open`/`--allow-remote`/`--print-path` 非法组合均 exit 2。
- **清理**：删除本次 `preview/<account_hash>/`（含 `.locks`）与空预览根目录、`/tmp/p15-*` 截图/日志/Chrome profile；`git status` 干净，仓库无真实邮件内容或凭据；本地 DB 仅正常缓存了本次读取的 HTML。
- **观察（已修复）**：S/MIME 内层非 ASCII 附件文件名若为 RFC 2047 encoded-word，`--agent`/`--open` 曾保留原始编码串（如 `=?utf-8?B?...?=`）；已修复为解码 B/Q encoded-word（非法编码保留原文）并补单测，真实加密邮件中文附件名验证正常。`--open` 复验（2026-12-24）：726 头栏显示解码后的中文附件名，原 `.bin` 内嵌图因扩展名解码通过三校验转为可点击的 `attachment-3.png`，普通 xlsx 仍为 `attachment-2.bin` 无链接；3651 两个中文 PDF 名正常显示且均落 `.bin` 无链接；index/body 无 `=?` 残留，Chrome headless 截图确认显示，预览目录与临时文件已清理。Windows 兼容验收此前已记录（`ShellExecuteW` 拉起 Chrome），Edge 未单独列出复测。
- **结论**：P15 主控 macOS 真实环境验收通过，P15 已完成。
