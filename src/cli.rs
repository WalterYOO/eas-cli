//! CLI 定义（clap derive）。
//!
//! 子命令：`login` / `whoami` / `version` / `folders` / `sync` / `watch` / `list` / `search` /
//! `read` / `show` / `attachments` / `download` / `send` / `certs` / `mark` / `move` / `delete` /
//! `smime show`；全局 `--config PATH`、`--json`、`--quiet`。

use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(
    name = "eas-cli",
    version,
    about = "Cross-platform CLI email client for EAS 12.0 (Exchange ActiveSync)",
    long_about = "跨平台（macOS/Windows）命令行邮件客户端：通过 EAS 12.0（Exchange ActiveSync）访问公司邮箱。\n\n\
常用流程：\n  \
  eas-cli login --email you@example.com --server mail.example.com\n  \
  eas-cli folders\n  \
  eas-cli sync\n  \
  eas-cli list\n  \
  eas-cli read 1\n  \
  eas-cli send --to bob@example.com --subject \"hi\" --body \"hello\"\n\n\
约定：\n  \
  - read/show/attachments/download/mark/move/delete 等邮件命令默认用文件夹内顺序序号（1 = 最新）；--id 可改用本地数字 id 或 ServerId 唯一前缀。\n  \
  - 密码只存系统凭据库：macOS Keychain / Windows Credential Manager（service=\"eas-cli\"，account=邮箱）；EAS_PASSWORD 可临时覆盖（不安全，仅供脚本/测试）。\n  \
  - 配置文件默认 ~/.config/eas-cli/config.toml（Windows 为 %APPDATA%\\eas-cli\\config.toml，并兼容 ~/.config/eas-cli/config.toml），可用 --config PATH 覆盖；--json 输出结构化 JSON（错误始终写 stderr）。\n  \
  - 默认文件夹按文件夹类型解析为收件箱（不依赖 server_id）；-f/--folder 接受显示名或 server_id。\n  \
  - read 默认显示纯文本（为空时自动回退到 HTML 并转可读文本）；read --html 显示原始 HTML 正文。\n  \
  - S/MIME 收信：未配置 [smime] pfx_path 时，macOS 用登录钥匙串身份（security cms），Windows 用原生证书库 CurrentUser\\My（可用 [smime] cert_thumbprint 指定证书）；配置 pfx_path 时用 openssl（密码来自 pfx_password_env 默认 EAS_PFX_PASSWORD，仅传子进程环境，不入配置/日志）。\n  \
  - S/MIME 发信：--sign/--encrypt 使用 [smime] pfx_path 或 --pfx PATH（openssl；密码来自 pfx_password_env 或 --pfx-pass-stdin）；Windows 未配置 pfx_path 时签名取原生证书库 CurrentUser\\My 身份、加密走原生 CryptoAPI。\n  \
  - 退出码：0 成功；1 一般/配置/数据库错误；2 用法错误；3 认证失败；4 网络错误；5 协议/服务器 Status 错误；130/143 被 SIGINT/SIGTERM 中断。"
)]
pub struct Cli {
    /// 配置文件路径（默认 ~/.config/eas-cli/config.toml；Windows 默认 %APPDATA%\eas-cli\config.toml）
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// 以 JSON 输出（错误信息仍写 stderr，不污染 stdout）
    #[arg(long, global = true)]
    pub json: bool,

    /// 静默模式：`sync` 与 `watch` 抑制 stderr 进度与 stdout 汇总（与 --json 同用时仍输出 JSON；错误仍写 stderr）
    #[arg(short = 'q', long = "quiet", global = true)]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum Command {
    /// 配置账号、验证凭据（FolderSync）并把密码存入系统凭据库（Keychain / Credential Manager）
    ///
    /// --email 与 --server 会先校验/归一化（server 只接受裸主机名：
    /// 不带 scheme、端口、路径或空白）。同一账号重复 login 会更新密码/服务器配置
    /// 并保留 device_id；换成不同邮箱会替换配置中的账号、生成新的 device_id，
    /// 旧 Keychain / Credential Manager 条目保留不动。
    Login {
        /// 邮箱地址（如 you@example.com）
        #[arg(long, value_name = "EMAIL")]
        email: String,

        /// EAS 服务器主机名（只填主机名，如 mail.example.com；不含 https://、端口或路径）
        #[arg(long, value_name = "HOSTNAME")]
        server: String,

        /// 从标准输入读取密码（仅第一行），用于自动化；省略时交互式不回显输入（需 TTY）
        #[arg(long)]
        password_stdin: bool,
    },

    /// 显示当前账号 / 服务器 / device_id（读取本地配置，不联网）
    Whoami,

    /// 显示版本号（与 --version 一致；支持 --json）
    Version,

    /// 列出服务器文件夹（server_id / 名称 / 类型 / 本地总数与未读数）
    Folders,

    /// 同步邮件到本地 SQLite（默认收件箱；支持增量）
    ///
    /// 进度写 stderr，结果摘要写 stdout；--json 输出结构化结果（elapsed_ms 为数值）。
    /// --quiet 抑制 stderr 进度与 stdout 摘要（与 --json 同用时仍输出 JSON）。
    Sync {
        /// 指定文件夹（显示名如 收件箱，或 server_id 如 1）；默认收件箱
        #[arg(
            short = 'f',
            long = "folder",
            value_name = "NAME",
            conflicts_with = "all"
        )]
        folder: Option<String>,

        /// 同步所有邮件类型文件夹（收件箱/草稿/已删除/已发送/垃圾邮件）
        #[arg(long = "all")]
        all: bool,
    },

    /// 长轮询监听邮件文件夹（Ping；有变化时自动对变化文件夹执行增量 sync）
    ///
    /// 默认监听收件箱；-f 可重复指定多个文件夹；--all 监听所有邮件类型文件夹。
    /// 每轮心跳有变化时对变化文件夹增量同步并输出摘要；--json 输出 NDJSON 事件行。
    Watch {
        /// 监听文件夹（显示名如 收件箱，或 server_id 如 1；可重复）；省略且未 --all 时默认收件箱
        #[arg(
            short = 'f',
            long = "folder",
            value_name = "NAME",
            action = clap::ArgAction::Append,
            conflicts_with = "all"
        )]
        folder: Vec<String>,

        /// 监听所有邮件类型文件夹（收件箱/草稿/已删除/已发送/垃圾邮件）
        #[arg(long = "all")]
        all: bool,

        /// 心跳秒数（合法范围 60..=8000）
        #[arg(
            long = "heartbeat",
            value_name = "SECONDS",
            default_value_t = crate::eas::ping::DEFAULT_HEARTBEAT
        )]
        heartbeat: u32,

        /// 只执行一轮 Ping（有变化则同步后）并退出，便于脚本/测试
        #[arg(long = "once")]
        once: bool,
    },

    /// 列出本地缓存的邮件（默认收件箱，按时间倒序；不联网）
    ///
    /// 表格同时显示顺序序号 `#`（文件夹内按 received_at DESC, id DESC 排名的 1-based
    /// 序号，最新 = 1）与本地 `id` 列；--reverse 反向展示（旧→新）但序号不变。
    /// 需要先 `eas-cli sync` 建立本地库。
    List {
        /// 指定文件夹（显示名或 server_id）；默认收件箱
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 仅显示未读邮件
        #[arg(long = "unread")]
        unread: bool,

        /// 最多显示条数
        #[arg(short = 'n', long = "limit", value_name = "N", default_value_t = 20)]
        limit: u32,

        /// 本地搜索（subject / from / body）
        #[arg(long = "search", value_name = "TEXT")]
        search: Option<String>,

        /// 兼容保留（id 列已始终显示）
        #[arg(long = "id", hide = true)]
        by_id: bool,

        /// 反向展示（旧→新）；每行顺序序号仍按由新到旧计算
        #[arg(long = "reverse")]
        reverse: bool,
    },

    /// 本地搜索邮件（subject / from / body，大小写不敏感；默认跨全部本地文件夹）
    Search {
        /// 搜索关键词（非空；subject / from / body 子串匹配）
        #[arg(value_name = "QUERY", value_parser = parse_non_empty_query)]
        query: String,

        /// 限定单个文件夹（显示名或 server_id）；省略时搜索全部本地文件夹
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 仅显示未读邮件
        #[arg(long = "unread")]
        unread: bool,

        /// 最多显示条数
        #[arg(short = 'n', long = "limit", value_name = "N", default_value_t = 20)]
        limit: u32,
    },

    /// 读取邮件（默认按文件夹内顺序序号，1 = 最新）；默认终端富文本，--agent 结构化 JSON，--open 本地预览
    ///
    /// 默认位置参数为顺序序号（默认收件箱或 -f 指定文件夹，按 received_at DESC, id DESC 排名）。
    /// --id 时按原有规则解析：纯数字优先本地 message id，否则 ServerId 唯一前缀（不唯一时
    /// 报错并列出候选）。--latest 直接读当前文件夹最新一封（--reverse 取最旧一封）。
    /// 默认 human 从 HTML 解析终端富文本；--agent 输出 schema v1 JSON；--open 生成并打开本地
    /// 预览页（--allow-remote 放行 HTTPS 图片，--print-path 只打印 index.html 路径）。
    /// --html/--json 保持旧原始 HTML/JSON 语义（--html --fetch 同时刷新纯文本与 HTML）；
    /// 非 S/MIME 与顶层 detached 签名在 HTML 缺失/未完整时自动 Fetch BodyPreference Type=2。
    Read {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(
            value_name = "TARGET",
            required_unless_present = "latest",
            allow_negative_numbers = true
        )]
        target: Option<String>,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 直接读取当前文件夹最新一封（seq 1）；与 --reverse 连用取最旧一封
        #[arg(long = "latest", conflicts_with_all = ["target", "by_id"])]
        latest: bool,

        /// 与 --latest 连用：取当前文件夹最旧一封
        #[arg(long = "reverse", requires = "latest", conflicts_with_all = ["target", "by_id"])]
        reverse: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 强制重新通过 ItemOperations Fetch 取全文
        #[arg(long = "fetch")]
        fetch: bool,

        /// 读取并显示原始 HTML 正文（不转成文本；未缓存时 Fetch BodyPreference Type=2）
        #[arg(
            long = "html",
            conflicts_with_all = ["agent", "open"]
        )]
        html: bool,

        /// 输出供 agent 消费的结构化 JSON（schema_version=1，body.format=eas-blocks-v1）
        #[arg(long = "agent", conflicts_with_all = ["json", "html", "open"])]
        agent: bool,

        /// 生成并打开本地可视化预览页（净化后的原 HTML DOM）
        #[arg(long = "open", conflicts_with_all = ["json", "html", "agent"])]
        open: bool,

        /// 与 --open 连用：允许正文加载 HTTPS 远程图片（其它远程资源仍阻止）
        #[arg(long = "allow-remote", requires = "open", conflicts_with_all = ["agent", "json", "html"])]
        allow_remote: bool,

        /// 与 --open 连用：生成预览但不启动浏览器，stdout 仅输出 index.html 绝对路径
        #[arg(long = "print-path", requires = "open", conflicts_with_all = ["agent", "json", "html"])]
        print_path: bool,
    },

    /// 查看邮件元信息（默认按顺序序号；不输出正文、不 Fetch、不联网）
    ///
    /// 输出 seq / 本地 id / server_id / 文件夹 / 地址 / 主题 / 已读 / 重要度 /
    /// message_class / body_state / has_attachments / smime 状态与附件元信息。
    Show {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(
            value_name = "TARGET",
            required_unless_present = "latest",
            allow_negative_numbers = true
        )]
        target: Option<String>,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 查看当前文件夹最新一封（seq 1）；与 --reverse 连用取最旧一封
        #[arg(long = "latest", conflicts_with_all = ["target", "by_id"])]
        latest: bool,

        /// 与 --latest 连用：取当前文件夹最旧一封
        #[arg(long = "reverse", requires = "latest", conflicts_with_all = ["target", "by_id"])]
        reverse: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,
    },

    /// 列出邮件附件（默认按顺序序号；不联网）
    Attachments {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,
    },

    /// 下载邮件附件（ItemOperations Fetch；默认写入 attachments 目录，或用 -o PATH）
    Download {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 本地 attachment id 或 file_reference（唯一前缀）
        attach_id: String,

        /// 保存路径（省略时写入默认 attachments 目录；给出时自动创建父目录）
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<PathBuf>,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,
    },

    /// 导出原始 MIME 为 .eml（ItemOperations Fetch Body.Type=4 + MIMESupport=2）
    ///
    /// 联网取服务器存储的原始 RFC 822 MIME（不解密、不验签、不重新编码、不改 CRLF）；
    /// 不改本地业务数据。默认写到 <data_dir>/eml/<safe_account>-<account_id>/<safe_server_id>.eml，
    /// 已存在时原子追加 -2/-3… 不覆盖；-o 指定目标文件（父目录自动创建，已存在则原子替换）。
    Export {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 输出文件路径（省略时写入默认 eml 目录；给出时自动创建父目录，允许原子替换）
        #[arg(short = 'o', long = "output", value_name = "PATH")]
        output: Option<PathBuf>,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（忽略 -f）
        #[arg(long = "id")]
        by_id: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,
    },

    /// 通过 EAS 12.0 SendMail 发送邮件（raw MIME；可选 S/MIME 签名/加密）
    ///
    /// 默认发送 text/plain（--html 为 text/html）；Bcc 地址写入提交给服务器的 raw MIME
    /// 供路由，但 dry-run/JSON/human 输出只显示数量不展示地址。--dry-run 不联网、不取密码、
    /// 不读 pfx/证书。S/MIME 模式：--sign 仅签名、--encrypt 仅加密、两者同用为先签名后加密；
    /// 收件人证书优先读本地缓存，缺失时查询 GAL（certs 命令可预热/查看）。
    /// Windows 未配置 --pfx / [smime] pfx_path 时，签名使用 CurrentUser\My 原生证书库身份
    /// （多张匹配可用 [smime] cert_thumbprint 指定），加密使用原生 CryptoAPI。
    Send {
        /// 收件人地址（可重复；整串交给共享地址解析器，支持逗号分隔/引号内逗号；--reply-to 时可省略，`--to ""` 表示显式清空）
        #[arg(long = "to", value_name = "ADDR", allow_hyphen_values = true)]
        to: Option<Vec<String>>,

        /// 抄送地址（可重复；整串交给共享地址解析器，支持逗号分隔/引号内逗号；`--cc ""` 表示显式清空）
        #[arg(long = "cc", value_name = "ADDR", allow_hyphen_values = true)]
        cc: Option<Vec<String>>,

        /// 密送地址（可重复；整串交给共享地址解析器）；写入 MIME 的 Bcc 头供服务器路由，CLI 输出只显示数量不展示地址
        #[arg(long = "bcc", value_name = "ADDR", allow_hyphen_values = true)]
        bcc: Vec<String>,

        /// 邮件主题（无 --reply-to/--eml 时必填）
        #[arg(
            long = "subject",
            value_name = "TEXT",
            required_unless_present_any = ["reply_to", "eml"],
            allow_hyphen_values = true
        )]
        subject: Option<String>,

        /// 回复原邮件（本地 message.id，正整数）；省略的字段按原邮件自动推导
        #[arg(long = "reply-to", value_name = "LOCAL_ID", allow_hyphen_values = true)]
        reply_to: Option<String>,

        /// 回复全部（主地址 + 原 To/Cc；仅 --reply-to 时可用）
        #[arg(long = "all", requires = "reply_to")]
        all: bool,

        /// 不引用原邮件正文（仅 --reply-to 时可用；此时必须显式提供 --body/--body-file）
        #[arg(long = "no-quote", requires = "reply_to")]
        no_quote: bool,

        /// 正文文本（与 --body-file 二选一；无 --reply-to/--eml 时必填）
        #[arg(
            long = "body",
            value_name = "TEXT",
            conflicts_with = "body_file",
            required_unless_present_any = ["body_file", "reply_to", "eml"],
            allow_hyphen_values = true
        )]
        body: Option<String>,

        /// 从文件读取正文（UTF-8；`-` 表示标准输入；与 --body 二选一；无 --reply-to/--eml 时必填）
        #[arg(
            long = "body-file",
            value_name = "PATH",
            conflicts_with = "body",
            required_unless_present_any = ["body", "reply_to", "eml"],
            allow_hyphen_values = true
        )]
        body_file: Option<PathBuf>,

        /// 正文按 text/html 发送（默认 text/plain）
        #[arg(long = "html")]
        html: bool,

        /// 添加附件（可重复）
        #[arg(long = "attach", value_name = "PATH", allow_hyphen_values = true)]
        attach: Vec<PathBuf>,

        /// 只构造并打印 MIME 头/摘要，不联网、不取密码、不读 pfx/证书
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// 不要求服务器保存已发送副本（默认 SaveInSentItems=1；本服务器实测不生效）
        #[arg(long = "no-save-sent")]
        no_save_sent: bool,

        /// 对邮件做 S/MIME 签名（opaque signed-data；Windows 默认用当前用户证书库身份，其它平台需要 pfx 身份）
        #[arg(long = "sign")]
        sign: bool,

        /// 对邮件做 S/MIME 加密（收件人证书从本地缓存/GAL 获取；缺证书时失败不发送）
        #[arg(long = "encrypt")]
        encrypt: bool,

        /// 覆盖 [smime] pfx_path 的 PKCS#12 身份文件路径（配置后始终用 openssl）
        #[arg(long = "pfx", value_name = "PATH", allow_hyphen_values = true)]
        pfx: Option<PathBuf>,

        /// 从标准输入读取一行作为 PKCS#12 密码（不能与 --body-file - 同用）
        #[arg(long = "pfx-pass-stdin")]
        pfx_pass_stdin: bool,

        /// 直接发送原始 EML 文件（CRLF、UTF-8/ASCII、≤64 MiB；与所有内容/收件人/S/MIME 参数冲突）
        ///
        /// 强制校验顶层 From 与当前账号一致；收件人只取顶层 To/Cc/Bcc。原样透传，不重签/加密。
        #[arg(
            long = "eml",
            value_name = "FILE",
            allow_hyphen_values = true,
            conflicts_with_all = [
                "to",
                "cc",
                "bcc",
                "subject",
                "reply_to",
                "all",
                "no_quote",
                "body",
                "body_file",
                "html",
                "attach",
                "sign",
                "encrypt",
                "pfx",
                "pfx_pass_stdin"
            ]
        )]
        eml: Option<PathBuf>,

        /// 接受 From 修正：仅将顶层 From 重写为当前账号邮箱（仅 --eml 时可用）
        #[arg(
            long = "fix-from",
            requires = "eml",
            conflicts_with_all = [
                "to",
                "cc",
                "bcc",
                "subject",
                "reply_to",
                "all",
                "no_quote",
                "body",
                "body_file",
                "html",
                "attach",
                "sign",
                "encrypt",
                "pfx",
                "pfx_pass_stdin"
            ]
        )]
        fix_from: bool,
    },

    /// 直接回复并发送邮件（不建草稿；线程头自动构建，支持 S/MIME）
    ///
    /// TARGET 规则同 read/mark；--no-quote 时必须显式提供 --body/--body-file；
    /// 省略 --body/--body-file 时引用原邮件正文。不接受 --to/--cc/--subject，
    /// 需要覆写时用 `send --reply-to <LOCAL_ID>`。--dry-run 不联网、不取密码、不 Fetch。
    Reply {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 回复正文文本（与 --body-file 二选一；可省略以只引用原文）
        #[arg(
            long = "body",
            value_name = "TEXT",
            conflicts_with = "body_file",
            allow_hyphen_values = true
        )]
        body: Option<String>,

        /// 从文件读取正文（UTF-8；`-` 表示标准输入；与 --body 二选一）
        #[arg(
            long = "body-file",
            value_name = "PATH",
            conflicts_with = "body",
            allow_hyphen_values = true
        )]
        body_file: Option<PathBuf>,

        /// 回复正文按 text/html 发送（默认 text/plain）
        #[arg(long = "html")]
        html: bool,

        /// 添加附件（可重复）
        #[arg(long = "attach", value_name = "PATH", allow_hyphen_values = true)]
        attach: Vec<PathBuf>,

        /// 密送地址（可重复；整串交给共享地址解析器；输出只显示数量）
        #[arg(long = "bcc", value_name = "ADDR", allow_hyphen_values = true)]
        bcc: Vec<String>,

        /// 回复全部（主地址 + 原 To/Cc，排除自身）
        #[arg(long = "all")]
        all: bool,

        /// 不引用原邮件正文（此时必须显式提供 --body/--body-file）
        #[arg(long = "no-quote")]
        no_quote: bool,

        /// 只构造并打印 MIME 头/摘要，不联网、不取密码、不读 pfx/证书、不 Fetch
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// 不要求服务器保存已发送副本
        #[arg(long = "no-save-sent")]
        no_save_sent: bool,

        /// 对邮件做 S/MIME 签名
        #[arg(long = "sign")]
        sign: bool,

        /// 对邮件做 S/MIME 加密
        #[arg(long = "encrypt")]
        encrypt: bool,

        /// 覆盖 [smime] pfx_path 的 PKCS#12 身份文件路径
        #[arg(long = "pfx", value_name = "PATH", allow_hyphen_values = true)]
        pfx: Option<PathBuf>,

        /// 从标准输入读取一行作为 PKCS#12 密码（不能与 --body-file - 同用）
        #[arg(long = "pfx-pass-stdin")]
        pfx_pass_stdin: bool,
    },

    /// 查询收件人 S/MIME 证书（缓存优先，缺失时查询 GAL 并写缓存）
    Certs {
        /// 收件人邮箱地址（可重复，或用逗号分隔多个）
        #[arg(value_name = "EMAIL", required = true, value_delimiter = ',')]
        emails: Vec<String>,

        /// 强制重新向 GAL 查询并更新缓存
        #[arg(long = "refresh")]
        refresh: bool,
    },

    /// 标记邮件已读/未读（默认按顺序序号；Sync Commands.Change；需要本地 SyncKey）
    #[command(group(
        clap::ArgGroup::new("mark_state")
            .required(true)
            .args(["read", "unread"])
    ))]
    Mark {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 标记为已读（与 --unread 二选一）
        #[arg(long = "read", conflicts_with = "unread")]
        read: bool,

        /// 标记为未读（与 --read 二选一）
        #[arg(long = "unread", conflicts_with = "read")]
        unread: bool,
    },

    /// 移动邮件到指定文件夹（默认按顺序序号；MoveItems）
    Move {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 目标文件夹（显示名如 垃圾邮件，或 server_id 如 5）
        #[arg(value_name = "FOLDER")]
        destination: String,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 源邮件所在文件夹（显示名或 server_id，用于计算序号）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,
    },

    /// 删除邮件（默认按顺序序号；默认移入已删除；--permanent 永久删除）
    Delete {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,

        /// 永久删除（DeletesAsMoves=0），不进入已删除文件夹
        #[arg(long = "permanent")]
        permanent: bool,
    },

    /// 草稿操作（新建/替换式编辑/发送/永久删除；固定操作草稿箱 Type=3，不使用 -f）
    Draft {
        #[command(subcommand)]
        action: DraftAction,
    },

    /// S/MIME：解密 / 验签后显示邮件（或查看签名状态）
    Smime {
        #[command(subcommand)]
        action: SmimeAction,
    },
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum DraftAction {
    /// 在草稿箱新建草稿（Sync Add + Body.Type=4 MIME；字段至少提供一个；不支持 --bcc）
    ///
    /// To/Cc/Subject/Body 均可省略；服务器允许无收件人/空主题/空正文。
    /// 不支持 --bcc（EAS Sync 不回传 Bcc）；需要密送请在 `draft send` 使用 --bcc。
    New {
        /// 收件人地址（可重复；整串交给共享地址解析器，支持逗号分隔/引号内逗号；省略表示无收件人，`--to ""` 表示显式空）
        #[arg(long = "to", value_name = "ADDR", allow_hyphen_values = true)]
        to: Option<Vec<String>>,

        /// 抄送地址（可重复；整串交给共享地址解析器，支持逗号分隔/引号内逗号；`--cc ""` 表示显式空）
        #[arg(long = "cc", value_name = "ADDR", allow_hyphen_values = true)]
        cc: Option<Vec<String>>,

        /// 不支持：草稿不保留 Bcc（仅 `draft send --bcc` 本次发送生效）
        #[arg(
            long = "bcc",
            value_name = "ADDR",
            hide = true,
            allow_hyphen_values = true
        )]
        bcc: Vec<String>,

        /// 回复原邮件（本地 message.id，正整数）；省略的字段按原邮件自动推导
        #[arg(long = "reply-to", value_name = "LOCAL_ID", allow_hyphen_values = true)]
        reply_to: Option<String>,

        /// 回复全部（主地址 + 原 To/Cc；仅 --reply-to 时可用）
        #[arg(long = "all", requires = "reply_to")]
        all: bool,

        /// 不引用原邮件正文（仅 --reply-to 时可用；允许空正文）
        #[arg(long = "no-quote", requires = "reply_to")]
        no_quote: bool,

        /// 邮件主题（省略表示空主题；--reply-to 时省略则自动推导）
        #[arg(long = "subject", value_name = "TEXT", allow_hyphen_values = true)]
        subject: Option<String>,

        /// 正文文本（与 --body-file 二选一；省略表示空正文）
        #[arg(
            long = "body",
            value_name = "TEXT",
            conflicts_with = "body_file",
            allow_hyphen_values = true
        )]
        body: Option<String>,

        /// 从文件读取正文（UTF-8；`-` 表示标准输入；与 --body 二选一）
        #[arg(
            long = "body-file",
            value_name = "PATH",
            conflicts_with = "body",
            allow_hyphen_values = true
        )]
        body_file: Option<PathBuf>,

        /// 正文按 text/html 存储（默认 text/plain）
        #[arg(long = "html")]
        html: bool,

        /// 添加附件（可重复）
        #[arg(long = "attach", value_name = "PATH", allow_hyphen_values = true)]
        attach: Vec<PathBuf>,
    },

    /// 从原始 EML 文件导入草稿（Sync Add Body.Type=4；字节保真；强制 From 校验）
    ///
    /// FILE 必须是普通文件路径（不支持 `-` 标准输入）。顶层 From 必须恰好是一个合法地址且与
    /// 当前账号大小写不敏感一致；不符/缺失/多个/非法默认拒绝，传 --fix-from 才仅重写顶层 From。
    /// `draft edit`/`draft send` 会按 P11 重建 MIME（非字节保真）；检查原始存储字节用 `export`/`send --eml`。
    Import {
        /// 原始 EML 文件路径（CRLF、UTF-8/ASCII、≤64 MiB；不支持 `-`）
        #[arg(value_name = "FILE", allow_hyphen_values = true)]
        file: PathBuf,

        /// 接受 From 修正：仅将顶层 From 重写为当前账号邮箱，其它 MIME 字节不变
        #[arg(long = "fix-from")]
        fix_from: bool,
    },

    /// 替换式编辑草稿（Sync Add 新 MIME 草稿 + Sync Delete 旧草稿；ServerId 会变化）
    ///
    /// 省略字段保持不变；空字符串/空列表清空；--html/--text 切换正文类型；
    /// 未给 --attach 保留现有附件，--attach 替换全部，--no-attach 清空。
    /// 不支持 --bcc（仅 `draft send --bcc` 本次发送生效）。
    Edit {
        /// 顺序序号（默认草稿箱内 1 = 最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 收件人地址（可重复；整串交给共享地址解析器；省略不变，空字符串清空）
        #[arg(long = "to", value_name = "ADDR", allow_hyphen_values = true)]
        to: Option<Vec<String>>,

        /// 抄送地址（可重复；整串交给共享地址解析器；省略不变，空字符串清空）
        #[arg(long = "cc", value_name = "ADDR", allow_hyphen_values = true)]
        cc: Option<Vec<String>>,

        /// 不支持：草稿不保留 Bcc（仅 `draft send --bcc` 本次发送生效）
        #[arg(
            long = "bcc",
            value_name = "ADDR",
            hide = true,
            allow_hyphen_values = true
        )]
        bcc: Vec<String>,

        /// 邮件主题（省略不变，空字符串清空）
        #[arg(long = "subject", value_name = "TEXT", allow_hyphen_values = true)]
        subject: Option<String>,

        /// 新正文文本（省略不变；与 --body-file 二选一）
        #[arg(
            long = "body",
            value_name = "TEXT",
            conflicts_with = "body_file",
            allow_hyphen_values = true
        )]
        body: Option<String>,

        /// 从文件读取新正文（UTF-8；`-` 表示标准输入；与 --body 二选一）
        #[arg(
            long = "body-file",
            value_name = "PATH",
            conflicts_with = "body",
            allow_hyphen_values = true
        )]
        body_file: Option<PathBuf>,

        /// 正文类型切换为 text/html（与 --text 二选一）
        #[arg(long = "html", conflicts_with = "text")]
        html: bool,

        /// 正文类型切换为 text/plain（与 --html 二选一）
        #[arg(long = "text", conflicts_with = "html")]
        text: bool,

        /// 替换全部附件（可重复；省略则保留现有附件）
        #[arg(
            long = "attach",
            value_name = "PATH",
            conflicts_with = "no_attach",
            allow_hyphen_values = true
        )]
        attach: Vec<PathBuf>,

        /// 清空全部附件（与 --attach 二选一）
        #[arg(long = "no-attach", conflicts_with = "attach")]
        no_attach: bool,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,
    },

    /// 发送草稿（复用 SendMail/MIME/S-MIME 管线；成功后永久删除草稿）
    ///
    /// 发送前至少需要 1 个收件人（To/Cc/--bcc）；Bcc 仅本次发送生效且输出只显示数量。
    /// SendMail 成功但删草稿失败时退出码仍为 0（sent=true, draft_deleted=false + warning）。
    Send {
        /// 顺序序号（默认草稿箱内 1 = 最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 密送地址（可重复；整串交给共享地址解析器）；仅本次发送生效，输出只显示数量
        #[arg(long = "bcc", value_name = "ADDR", allow_hyphen_values = true)]
        bcc: Vec<String>,

        /// 对邮件做 S/MIME 签名
        #[arg(long = "sign")]
        sign: bool,

        /// 对邮件做 S/MIME 加密（缺证书时失败不发送）
        #[arg(long = "encrypt")]
        encrypt: bool,

        /// 覆盖 [smime] pfx_path 的 PKCS#12 身份文件路径
        #[arg(long = "pfx", value_name = "PATH", allow_hyphen_values = true)]
        pfx: Option<PathBuf>,

        /// 从标准输入读取一行作为 PKCS#12 密码
        #[arg(long = "pfx-pass-stdin")]
        pfx_pass_stdin: bool,

        /// 只输出解析后的字段/收件人/附件元信息计划；不联网、不取密码、不读 pfx/证书、不 Fetch
        #[arg(long = "dry-run")]
        dry_run: bool,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,
    },

    /// 永久删除草稿（Sync Delete，DeletesAsMoves=0；不进入已删除文件夹）
    Delete {
        /// 顺序序号（默认草稿箱内 1 = 最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 仅清理本地草稿行（远端草稿已删除但本地清理失败后的恢复；不访问服务器/不取密码）
        #[arg(long = "local")]
        local: bool,
    },
}

#[derive(Debug, Subcommand, PartialEq, Eq)]
pub enum SmimeAction {
    /// 解密/验签并显示指定邮件（默认按顺序序号；macOS 钥匙串 / Windows 证书库身份，或 [smime] pfx_path + 环境变量密码）
    Show {
        /// 顺序序号（默认，1 = 文件夹内最新）；--id 时为本地 message id 或 ServerId 唯一前缀
        #[arg(value_name = "TARGET", allow_negative_numbers = true)]
        target: String,

        /// 按本地 message id 或 ServerId 唯一前缀解析 TARGET（兼容旧用法）
        #[arg(long = "id")]
        by_id: bool,

        /// 序号所属文件夹（显示名或 server_id）；默认收件箱（--id 模式忽略）
        #[arg(short = 'f', long = "folder", value_name = "NAME")]
        folder: Option<String>,
    },
}

/// 空（或纯空白）搜索关键词在 clap 解析阶段拒绝，返回用法错误（退出码 2）。
fn parse_non_empty_query(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        Err("search query must not be empty".to_string())
    } else {
        Ok(raw.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(args)
    }

    #[test]
    fn parses_login_with_password_stdin() {
        let cli = parse(&[
            "eas-cli",
            "login",
            "--email",
            "alice@example.com",
            "--server",
            "mail.example.com",
            "--password-stdin",
        ])
        .expect("parse login");
        assert!(!cli.json);
        assert!(cli.config.is_none());
        assert_eq!(
            cli.command,
            Command::Login {
                email: "alice@example.com".to_string(),
                server: "mail.example.com".to_string(),
                password_stdin: true,
            }
        );
    }

    #[test]
    fn parses_login_without_password_stdin() {
        let cli = parse(&[
            "eas-cli",
            "--json",
            "login",
            "--email",
            "alice@example.com",
            "--server",
            "mail.example.com",
        ])
        .expect("parse login");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Login {
                email: "alice@example.com".to_string(),
                server: "mail.example.com".to_string(),
                password_stdin: false,
            }
        );
    }

    #[test]
    fn parses_global_options_before_or_after_subcommand() {
        let cli = parse(&["eas-cli", "--config", "/tmp/eas.toml", "whoami", "--json"])
            .expect("parse whoami");
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/eas.toml")));
        assert!(cli.json);
        assert_eq!(cli.command, Command::Whoami);

        let cli =
            parse(&["eas-cli", "folders", "--config", "/tmp/other.toml"]).expect("parse folders");
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/other.toml")));
        assert!(!cli.json);
        assert_eq!(cli.command, Command::Folders);

        let cli = parse(&["eas-cli", "version"]).expect("parse version");
        assert_eq!(cli.command, Command::Version);
    }

    #[test]
    fn parses_folders_json() {
        let cli = parse(&["eas-cli", "folders", "--json"]).expect("parse folders");
        assert!(cli.json);
        assert_eq!(cli.command, Command::Folders);
    }

    #[test]
    fn parses_sync_default_folder_and_all() {
        let cli = parse(&["eas-cli", "sync"]).expect("parse sync");
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "-f", "收件箱"]).expect("parse sync -f");
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: Some("收件箱".to_string()),
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "--folder", "5", "--json"]).expect("parse sync f");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: Some("5".to_string()),
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "--all"]).expect("parse sync --all");
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: true,
            }
        );

        // -f 与 --all 互斥。
        assert!(parse(&["eas-cli", "sync", "-f", "1", "--all"]).is_err());
    }

    #[test]
    fn parses_watch_defaults_and_flags() {
        let cli = parse(&["eas-cli", "watch"]).expect("parse watch");
        assert_eq!(
            cli.command,
            Command::Watch {
                folder: vec![],
                all: false,
                heartbeat: 60,
                once: false,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "watch",
            "-f",
            "收件箱",
            "--folder",
            "5",
            "--heartbeat",
            "300",
            "--once",
            "--json",
        ])
        .expect("parse watch flags");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Watch {
                folder: vec!["收件箱".to_string(), "5".to_string()],
                all: false,
                heartbeat: 300,
                once: true,
            }
        );

        let cli = parse(&["eas-cli", "watch", "--all", "--heartbeat", "8000"])
            .expect("parse watch --all");
        assert_eq!(
            cli.command,
            Command::Watch {
                folder: vec![],
                all: true,
                heartbeat: 8000,
                once: false,
            }
        );

        // -f 与 --all 互斥；非数字/负数心跳为 clap 用法错误。
        assert!(parse(&["eas-cli", "watch", "-f", "1", "--all"]).is_err());
        assert!(parse(&["eas-cli", "watch", "--all", "-f", "1"]).is_err());
        assert!(parse(&["eas-cli", "watch", "--heartbeat", "abc"]).is_err());
        assert!(parse(&["eas-cli", "watch", "--heartbeat", "-60"]).is_err());
    }

    #[test]
    fn parses_list_defaults_and_all_flags() {
        let cli = parse(&["eas-cli", "list"]).expect("parse list");
        assert_eq!(
            cli.command,
            Command::List {
                folder: None,
                unread: false,
                limit: 20,
                search: None,
                by_id: false,
                reverse: false,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "list",
            "-f",
            "垃圾邮件",
            "--unread",
            "-n",
            "5",
            "--search",
            "report",
            "--id",
            "--reverse",
            "--json",
        ])
        .expect("parse list flags");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::List {
                folder: Some("垃圾邮件".to_string()),
                unread: true,
                limit: 5,
                search: Some("report".to_string()),
                by_id: true,
                reverse: true,
            }
        );

        let cli = parse(&["eas-cli", "list", "--limit", "100"]).expect("parse list --limit");
        assert_eq!(
            cli.command,
            Command::List {
                folder: None,
                unread: false,
                limit: 100,
                search: None,
                by_id: false,
                reverse: false,
            }
        );
        assert!(parse(&["eas-cli", "list", "-n", "not-a-number"]).is_err());
    }

    #[test]
    fn parses_read_with_seq_id_latest_and_fetch() {
        let cli = parse(&["eas-cli", "read", "42"]).expect("parse read");
        assert_eq!(
            cli.command,
            Command::Read {
                target: Some("42".to_string()),
                by_id: false,
                latest: false,
                reverse: false,
                folder: None,
                fetch: false,
                html: false,
                agent: false,
                open: false,
                allow_remote: false,
                print_path: false,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "read",
            "1:abc",
            "--id",
            "-f",
            "垃圾邮件",
            "--fetch",
            "--json",
        ])
        .expect("parse read --id");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Read {
                target: Some("1:abc".to_string()),
                by_id: true,
                latest: false,
                reverse: false,
                folder: Some("垃圾邮件".to_string()),
                fetch: true,
                html: false,
                agent: false,
                open: false,
                allow_remote: false,
                print_path: false,
            }
        );

        let cli = parse(&["eas-cli", "read", "--latest", "-f", "5"]).expect("read latest");
        assert_eq!(
            cli.command,
            Command::Read {
                target: None,
                by_id: false,
                latest: true,
                reverse: false,
                folder: Some("5".to_string()),
                fetch: false,
                html: false,
                agent: false,
                open: false,
                allow_remote: false,
                print_path: false,
            }
        );

        let cli = parse(&["eas-cli", "read", "--latest", "--reverse"]).expect("read oldest");
        assert_eq!(
            cli.command,
            Command::Read {
                target: None,
                by_id: false,
                latest: true,
                reverse: true,
                folder: None,
                fetch: false,
                html: false,
                agent: false,
                open: false,
                allow_remote: false,
                print_path: false,
            }
        );

        let cli = parse(&["eas-cli", "read", "42", "--html", "--fetch"]).expect("read html");
        assert_eq!(
            cli.command,
            Command::Read {
                target: Some("42".to_string()),
                by_id: false,
                latest: false,
                reverse: false,
                folder: None,
                fetch: true,
                html: true,
                agent: false,
                open: false,
                allow_remote: false,
                print_path: false,
            }
        );

        // 负数作为位置参数交给运行时校验（退出码 1，而非 clap 用法错误）。
        let cli = parse(&["eas-cli", "read", "-1"]).expect("parse negative target");
        assert_eq!(
            cli.command,
            Command::Read {
                target: Some("-1".to_string()),
                by_id: false,
                latest: false,
                reverse: false,
                folder: None,
                fetch: false,
                html: false,
                agent: false,
                open: false,
                allow_remote: false,
                print_path: false,
            }
        );

        assert!(parse(&["eas-cli", "read"]).is_err());
        assert!(parse(&["eas-cli", "read", "--latest", "42"]).is_err());
        assert!(parse(&["eas-cli", "read", "--latest", "--id", "42"]).is_err());
        assert!(parse(&["eas-cli", "read", "42", "--reverse"]).is_err());
        assert!(parse(&["eas-cli", "read", "42", "--id", "--reverse"]).is_err());
        assert!(parse(&["eas-cli", "read", "--reverse"]).is_err());
    }

    #[test]
    fn read_p15_mode_compatibility_matrix() {
        // 合法组合：--html --json 保留旧语义；agent/open 单独或 open+allow-remote/print-path。
        assert!(parse(&["eas-cli", "--json", "read", "1", "--html"]).is_ok());
        let cli = parse(&["eas-cli", "read", "1", "--agent"]).expect("agent");
        match cli.command {
            Command::Read {
                agent,
                open,
                allow_remote,
                print_path,
                html,
                ..
            } => {
                assert!(agent);
                assert!(!open && !allow_remote && !print_path && !html);
            }
            _ => panic!("expected read"),
        }
        let cli = parse(&[
            "eas-cli",
            "read",
            "1",
            "--open",
            "--allow-remote",
            "--print-path",
            "--fetch",
        ])
        .expect("open combo");
        match cli.command {
            Command::Read {
                agent,
                open,
                allow_remote,
                print_path,
                ..
            } => {
                assert!(open && allow_remote && print_path && !agent);
            }
            _ => panic!("expected read"),
        }

        // 互斥/requires：一律 clap 用法错误（退出码 2）。
        for args in [
            vec!["eas-cli", "read", "1", "--agent", "--json"],
            vec!["eas-cli", "read", "1", "--agent", "--html"],
            vec!["eas-cli", "read", "1", "--agent", "--open"],
            vec!["eas-cli", "read", "1", "--open", "--json"],
            vec!["eas-cli", "read", "1", "--open", "--html"],
            vec!["eas-cli", "read", "1", "--open", "--agent"],
            vec!["eas-cli", "read", "1", "--allow-remote"],
            vec!["eas-cli", "read", "1", "--print-path"],
            vec!["eas-cli", "read", "1", "--agent", "--print-path"],
            vec!["eas-cli", "read", "1", "--html", "--allow-remote"],
        ] {
            assert!(parse(&args).is_err(), "args should fail: {args:?}");
        }
    }

    #[test]
    fn parses_show_with_seq_id_latest_and_folder() {
        let cli = parse(&["eas-cli", "show", "3"]).expect("parse show");
        assert_eq!(
            cli.command,
            Command::Show {
                target: Some("3".to_string()),
                by_id: false,
                latest: false,
                reverse: false,
                folder: None,
            }
        );

        let cli = parse(&["eas-cli", "--json", "show", "1:abc", "--id", "-f", "收件箱"])
            .expect("parse show --id");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Show {
                target: Some("1:abc".to_string()),
                by_id: true,
                latest: false,
                reverse: false,
                folder: Some("收件箱".to_string()),
            }
        );

        let cli =
            parse(&["eas-cli", "show", "--latest", "--reverse", "-f", "5"]).expect("show oldest");
        assert_eq!(
            cli.command,
            Command::Show {
                target: None,
                by_id: false,
                latest: true,
                reverse: true,
                folder: Some("5".to_string()),
            }
        );

        assert!(parse(&["eas-cli", "show"]).is_err());
        assert!(parse(&["eas-cli", "show", "--latest", "3"]).is_err());
        assert!(parse(&["eas-cli", "show", "--latest", "--id", "3"]).is_err());
        assert!(parse(&["eas-cli", "show", "3", "--reverse"]).is_err());
        assert!(parse(&["eas-cli", "show", "--reverse"]).is_err());
    }

    #[test]
    fn parses_smime_show_with_json() {
        let cli = parse(&["eas-cli", "smime", "show", "1:abc"]).expect("parse smime show");
        assert!(!cli.json);
        assert_eq!(
            cli.command,
            Command::Smime {
                action: SmimeAction::Show {
                    target: "1:abc".to_string(),
                    by_id: false,
                    folder: None,
                },
            }
        );

        let cli = parse(&[
            "eas-cli", "smime", "show", "42", "--id", "-f", "5", "--json",
        ])
        .expect("parse smime show --json");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Smime {
                action: SmimeAction::Show {
                    target: "42".to_string(),
                    by_id: true,
                    folder: Some("5".to_string()),
                },
            }
        );
        assert!(parse(&["eas-cli", "smime"]).is_err());
        assert!(parse(&["eas-cli", "smime", "show"]).is_err());
        assert!(parse(&["eas-cli", "smime", "unknown", "1"]).is_err());
    }

    #[test]
    fn parses_attachments_and_download() {
        let cli = parse(&["eas-cli", "attachments", "42"]).expect("parse attachments");
        assert_eq!(
            cli.command,
            Command::Attachments {
                target: "42".to_string(),
                by_id: false,
                folder: None,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "attachments",
            "1:abc",
            "--id",
            "-f",
            "5",
            "--json",
        ])
        .expect("parse attachments");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Attachments {
                target: "1:abc".to_string(),
                by_id: true,
                folder: Some("5".to_string()),
            }
        );

        let cli = parse(&["eas-cli", "download", "42", "7"]).expect("parse download");
        assert_eq!(
            cli.command,
            Command::Download {
                target: "42".to_string(),
                attach_id: "7".to_string(),
                output: None,
                by_id: false,
                folder: None,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "--json",
            "download",
            "1:abc",
            "1:abc:1",
            "-o",
            "/tmp/out.bin",
            "--id",
            "-f",
            "垃圾邮件",
        ])
        .expect("parse download -o");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Download {
                target: "1:abc".to_string(),
                attach_id: "1:abc:1".to_string(),
                output: Some(PathBuf::from("/tmp/out.bin")),
                by_id: true,
                folder: Some("垃圾邮件".to_string()),
            }
        );

        let cli = parse(&["eas-cli", "download", "42", "7", "--output", "x.bin"])
            .expect("parse download --output");
        assert_eq!(
            cli.command,
            Command::Download {
                target: "42".to_string(),
                attach_id: "7".to_string(),
                output: Some(PathBuf::from("x.bin")),
                by_id: false,
                folder: None,
            }
        );

        assert!(parse(&["eas-cli", "attachments"]).is_err());
        assert!(parse(&["eas-cli", "download", "42"]).is_err());
    }

    #[test]
    fn login_requires_email_and_server() {
        assert!(parse(&["eas-cli", "login"]).is_err());
        assert!(parse(&["eas-cli", "login", "--email", "a@b.com"]).is_err());
        assert!(parse(&["eas-cli", "login", "--server", "mail.example.com"]).is_err());
    }

    #[test]
    fn missing_subcommand_is_error() {
        assert!(parse(&["eas-cli"]).is_err());
        assert!(parse(&["eas-cli", "--json"]).is_err());
    }

    #[test]
    fn unknown_subcommand_is_error() {
        assert!(parse(&["eas-cli", "frobnicate"]).is_err());
    }
    #[test]
    fn parses_send_with_body_and_default_flags() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "bob@example.com",
            "--subject",
            "hello",
            "--body",
            "body text",
        ])
        .expect("parse send");
        assert_eq!(
            cli.command,
            Command::Send {
                to: Some(vec!["bob@example.com".to_string()]),
                cc: None,
                bcc: Vec::new(),
                subject: Some("hello".to_string()),
                reply_to: None,
                all: false,
                no_quote: false,
                body: Some("body text".to_string()),
                body_file: None,
                html: false,
                attach: Vec::new(),
                dry_run: false,
                no_save_sent: false,
                sign: false,
                encrypt: false,
                pfx: None,
                pfx_pass_stdin: false,
                eml: None,
                fix_from: false,
            }
        );
    }

    #[test]
    fn parses_send_repeated_and_comma_separated_lists_and_flags() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "a@example.com,b@example.com",
            "--to",
            "c@example.com",
            "--cc",
            "d@example.com,e@example.com",
            "--bcc",
            "f@example.com",
            "--subject",
            "测试",
            "--body-file",
            "body.txt",
            "--html",
            "--attach",
            "a.txt",
            "--attach",
            "b.pdf",
            "--dry-run",
            "--no-save-sent",
        ])
        .expect("parse send flags");
        assert_eq!(
            cli.command,
            Command::Send {
                to: Some(vec![
                    "a@example.com,b@example.com".to_string(),
                    "c@example.com".to_string(),
                ]),
                cc: Some(vec!["d@example.com,e@example.com".to_string()]),
                bcc: vec!["f@example.com".to_string()],
                subject: Some("测试".to_string()),
                reply_to: None,
                all: false,
                no_quote: false,
                body: None,
                body_file: Some(PathBuf::from("body.txt")),
                html: true,
                attach: vec![PathBuf::from("a.txt"), PathBuf::from("b.pdf")],
                dry_run: true,
                no_save_sent: true,
                sign: false,
                encrypt: false,
                pfx: None,
                pfx_pass_stdin: false,
                eml: None,
                fix_from: false,
            }
        );
    }

    #[test]
    fn send_and_draft_new_distinguish_omitted_from_explicit_empty_to_cc() {
        let omitted = parse(&["eas-cli", "send", "--reply-to", "1", "--body", "x"])
            .expect("parse send omitted");
        match omitted.command {
            Command::Send { to, cc, .. } => {
                assert!(to.is_none());
                assert!(cc.is_none());
            }
            other => panic!("unexpected command {other:?}"),
        }

        let explicit = parse(&[
            "eas-cli",
            "send",
            "--reply-to",
            "1",
            "--to",
            "",
            "--cc",
            "",
            "--body",
            "x",
        ])
        .expect("parse send explicit empty");
        match explicit.command {
            Command::Send { to, cc, .. } => {
                assert_eq!(to, Some(vec!["".to_string()]));
                assert_eq!(cc, Some(vec!["".to_string()]));
            }
            other => panic!("unexpected command {other:?}"),
        }

        let draft_omitted = parse(&["eas-cli", "draft", "new", "--reply-to", "1", "--body", "x"])
            .expect("parse draft new omitted");
        match draft_omitted.command {
            Command::Draft {
                action: DraftAction::New { to, cc, .. },
            } => {
                assert!(to.is_none());
                assert!(cc.is_none());
            }
            other => panic!("unexpected command {other:?}"),
        }

        let draft_explicit = parse(&[
            "eas-cli",
            "draft",
            "new",
            "--reply-to",
            "1",
            "--to",
            "",
            "--cc",
            "",
            "--body",
            "x",
        ])
        .expect("parse draft new explicit empty");
        match draft_explicit.command {
            Command::Draft {
                action: DraftAction::New { to, cc, .. },
            } => {
                assert_eq!(to, Some(vec!["".to_string()]));
                assert_eq!(cc, Some(vec!["".to_string()]));
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn send_requires_subject_and_exactly_one_body_source() {
        assert!(parse(&["eas-cli", "send", "--to", "a@example.com", "--body", "x"]).is_err());
        assert!(parse(&["eas-cli", "send", "--to", "a@example.com", "--subject", "s"]).is_err());
        assert!(parse(&[
            "eas-cli",
            "send",
            "--subject",
            "s",
            "--body",
            "x",
            "--body-file",
            "f"
        ])
        .is_err());
    }

    #[test]
    fn parses_certs_command() {
        let cli = parse(&[
            "eas-cli",
            "certs",
            "a@example.com,b@example.com",
            "c@example.com",
            "--refresh",
            "--json",
        ])
        .expect("parse certs");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Certs {
                emails: vec![
                    "a@example.com".to_string(),
                    "b@example.com".to_string(),
                    "c@example.com".to_string(),
                ],
                refresh: true,
            }
        );

        let cli = parse(&["eas-cli", "certs", "a@example.com"]).expect("parse certs default");
        assert_eq!(
            cli.command,
            Command::Certs {
                emails: vec!["a@example.com".to_string()],
                refresh: false,
            }
        );
        assert!(parse(&["eas-cli", "certs"]).is_err());
    }

    #[test]
    fn parses_send_smime_flags() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "bob@example.com",
            "--subject",
            "s",
            "--body",
            "b",
            "--sign",
            "--encrypt",
            "--pfx",
            "id.p12",
            "--pfx-pass-stdin",
        ])
        .expect("parse smime send");
        assert_eq!(
            cli.command,
            Command::Send {
                to: Some(vec!["bob@example.com".to_string()]),
                cc: None,
                bcc: Vec::new(),
                subject: Some("s".to_string()),
                reply_to: None,
                all: false,
                no_quote: false,
                body: Some("b".to_string()),
                body_file: None,
                html: false,
                attach: Vec::new(),
                dry_run: false,
                no_save_sent: false,
                sign: true,
                encrypt: true,
                pfx: Some(PathBuf::from("id.p12")),
                pfx_pass_stdin: true,
                eml: None,
                fix_from: false,
            }
        );
    }

    #[test]
    fn send_allows_empty_body_text() {
        let cli = parse(&["eas-cli", "send", "--subject", "s", "--body", ""])
            .expect("empty body is still a body");
        match cli.command {
            Command::Send {
                body, body_file, ..
            } => {
                assert_eq!(body.as_deref(), Some(""));
                assert!(body_file.is_none());
            }
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn list_search_help_matches_searchable_fields() {
        let err = parse(&["eas-cli", "list", "--help"]).expect_err("help exits");
        let help = err.to_string();
        assert!(help.contains("subject / from / body"), "help={help}");
        assert!(
            !help.contains("subject / from / body / to"),
            "help must not mention to_addrs search: {help}"
        );
    }

    #[test]
    fn parses_mark_read_and_unread() {
        let cli = parse(&["eas-cli", "mark", "42", "--read"]).expect("parse mark read");
        assert_eq!(
            cli.command,
            Command::Mark {
                target: "42".to_string(),
                by_id: false,
                folder: None,
                read: true,
                unread: false,
            }
        );

        let cli = parse(&[
            "eas-cli", "mark", "1:abc", "--id", "-f", "5", "--unread", "--json",
        ])
        .expect("mark unread");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Mark {
                target: "1:abc".to_string(),
                by_id: true,
                folder: Some("5".to_string()),
                read: false,
                unread: true,
            }
        );

        // 必须二选一，且不能同时给出。
        assert!(parse(&["eas-cli", "mark", "42"]).is_err());
        assert!(parse(&["eas-cli", "mark", "42", "--read", "--unread"]).is_err());
        assert!(parse(&["eas-cli", "mark", "--read"]).is_err());
    }

    #[test]
    fn parses_move_and_delete() {
        let cli = parse(&["eas-cli", "move", "42", "垃圾邮件"]).expect("parse move");
        assert_eq!(
            cli.command,
            Command::Move {
                target: "42".to_string(),
                destination: "垃圾邮件".to_string(),
                by_id: false,
                folder: None,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "--json",
            "move",
            "1:abc",
            "5",
            "--id",
            "-f",
            "收件箱",
        ])
        .expect("move server id");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Move {
                target: "1:abc".to_string(),
                destination: "5".to_string(),
                by_id: true,
                folder: Some("收件箱".to_string()),
            }
        );
        assert!(parse(&["eas-cli", "move", "42"]).is_err());

        let cli = parse(&["eas-cli", "delete", "42"]).expect("parse delete");
        assert_eq!(
            cli.command,
            Command::Delete {
                target: "42".to_string(),
                by_id: false,
                folder: None,
                permanent: false,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "delete",
            "42",
            "--permanent",
            "--id",
            "-f",
            "5",
            "--json",
        ])
        .expect("parse permanent delete");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Delete {
                target: "42".to_string(),
                by_id: true,
                folder: Some("5".to_string()),
                permanent: true,
            }
        );
        assert!(parse(&["eas-cli", "delete"]).is_err());
    }

    #[test]
    fn parses_search_defaults_and_flags() {
        let cli = parse(&["eas-cli", "search", "report"]).expect("parse search");
        assert!(!cli.json);
        assert!(!cli.quiet);
        assert_eq!(
            cli.command,
            Command::Search {
                query: "report".to_string(),
                folder: None,
                unread: false,
                limit: 20,
            }
        );

        let cli = parse(&[
            "eas-cli",
            "--json",
            "search",
            "年度总结",
            "-f",
            "垃圾邮件",
            "--unread",
            "-n",
            "5",
        ])
        .expect("parse search flags");
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Search {
                query: "年度总结".to_string(),
                folder: Some("垃圾邮件".to_string()),
                unread: true,
                limit: 5,
            }
        );

        let cli = parse(&["eas-cli", "search", "x", "--limit", "1", "--folder", "1"])
            .expect("parse search long flags");
        match cli.command {
            Command::Search { limit, folder, .. } => {
                assert_eq!(limit, 1);
                assert_eq!(folder.as_deref(), Some("1"));
            }
            other => panic!("unexpected command {other:?}"),
        }

        assert!(parse(&["eas-cli", "search"]).is_err());
        assert!(parse(&["eas-cli", "search", ""]).is_err());
        assert!(parse(&["eas-cli", "search", "   "]).is_err());
        assert!(parse(&["eas-cli", "search", "x", "-n", "nope"]).is_err());
    }

    #[test]
    fn parses_global_quiet_and_sync_flags() {
        let cli = parse(&["eas-cli", "--quiet", "sync"]).expect("parse --quiet");
        assert!(cli.quiet);
        assert!(!cli.json);
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: false,
            }
        );

        let cli = parse(&["eas-cli", "sync", "--all", "--json", "-q"]).expect("parse -q");
        assert!(cli.quiet);
        assert!(cli.json);
        assert_eq!(
            cli.command,
            Command::Sync {
                folder: None,
                all: true,
            }
        );

        // -q 不与其它短选项冲突，可放在子命令后。
        let cli = parse(&["eas-cli", "list", "-q", "-n", "3"]).expect("parse list -q");
        assert!(cli.quiet);
        match cli.command {
            Command::List { limit, .. } => assert_eq!(limit, 3),
            other => panic!("unexpected command {other:?}"),
        }
    }

    #[test]
    fn top_level_help_lists_every_subcommand_and_conventions() {
        let err = parse(&["eas-cli", "--help"]).expect_err("help exits");
        assert_eq!(err.exit_code(), 0);
        let help = err.to_string();
        for command in [
            "login",
            "whoami",
            "folders",
            "sync",
            "list",
            "search",
            "read",
            "show",
            "attachments",
            "download",
            "send",
            "certs",
            "mark",
            "move",
            "delete",
            "smime",
        ] {
            assert!(help.contains(command), "help missing {command}: {help}");
        }
        for needle in [
            "--config",
            "--json",
            "--quiet",
            "ServerId",
            "Keychain",
            "EAS_PASSWORD",
            "EAS_PFX_PASSWORD",
            "退出码",
            "130",
            "143",
        ] {
            assert!(help.contains(needle), "help missing {needle}: {help}");
        }
        assert!(
            !help.contains("青"),
            "unexpected stale P-stage marker: {help}"
        );
        assert!(!help.contains("P5"), "help must not mention P5: {help}");
        assert!(!help.contains("not implemented"), "{help}");
    }

    #[test]
    fn version_flag_reports_package_version() {
        let err = parse(&["eas-cli", "--version"]).expect_err("version exits");
        assert_eq!(err.exit_code(), 0);
        let text = err.to_string();
        assert!(text.contains("eas-cli"), "version output={text}");
        assert!(
            text.contains(env!("CARGO_PKG_VERSION")),
            "version output={text}"
        );
    }

    #[test]
    fn every_subcommand_has_working_help() {
        for args in [
            vec!["eas-cli", "login", "--help"],
            vec!["eas-cli", "whoami", "--help"],
            vec!["eas-cli", "folders", "--help"],
            vec!["eas-cli", "sync", "--help"],
            vec!["eas-cli", "list", "--help"],
            vec!["eas-cli", "search", "--help"],
            vec!["eas-cli", "read", "--help"],
            vec!["eas-cli", "show", "--help"],
            vec!["eas-cli", "attachments", "--help"],
            vec!["eas-cli", "download", "--help"],
            vec!["eas-cli", "send", "--help"],
            vec!["eas-cli", "certs", "--help"],
            vec!["eas-cli", "mark", "--help"],
            vec!["eas-cli", "move", "--help"],
            vec!["eas-cli", "delete", "--help"],
            vec!["eas-cli", "smime", "--help"],
            vec!["eas-cli", "smime", "show", "--help"],
        ] {
            let err = parse(&args).expect_err("help exits");
            assert_eq!(err.exit_code(), 0, "args={args:?}");
            let help = err.to_string();
            assert!(
                !help.contains("not implemented")
                    && !help.contains("P5 实现")
                    && !help.contains("P8 实现"),
                "stale help for {args:?}: {help}"
            );
        }
    }

    #[test]
    fn login_help_mentions_hostname_only_and_device_id_policy() {
        let help = parse(&["eas-cli", "login", "--help"])
            .expect_err("help exits")
            .to_string();
        for needle in ["HOSTNAME", "主机名", "device_id", "Keychain", "stdin"] {
            assert!(help.contains(needle), "login help missing {needle}: {help}");
        }
    }

    #[test]
    fn read_and_certs_help_document_id_and_cert_rules() {
        let read_help = parse(&["eas-cli", "read", "--help"])
            .expect_err("help exits")
            .to_string();
        assert!(read_help.contains("ServerId"), "{read_help}");
        assert!(read_help.contains("message id"), "{read_help}");
        assert!(read_help.contains("--html"), "{read_help}");

        let certs_help = parse(&["eas-cli", "certs", "--help"])
            .expect_err("help exits")
            .to_string();
        assert!(certs_help.contains("GAL"), "{certs_help}");
        assert!(certs_help.contains("--refresh"), "{certs_help}");

        let send_help = parse(&["eas-cli", "send", "--help"])
            .expect_err("help exits")
            .to_string();
        for needle in ["--sign", "--encrypt", "--pfx", "--dry-run", "S/MIME"] {
            assert!(
                send_help.contains(needle),
                "send help missing {needle}: {send_help}"
            );
        }
        assert!(send_help.contains("CurrentUser\\My"), "{send_help}");
        assert!(send_help.contains("cert_thumbprint"), "{send_help}");

        let top_help = parse(&["eas-cli", "--help"])
            .expect_err("help exits")
            .to_string();
        assert!(top_help.contains("CurrentUser\\My"), "{top_help}");
        assert!(top_help.contains("cert_thumbprint"), "{top_help}");
    }

    #[test]
    fn clap_usage_errors_exit_2() {
        for args in [
            vec!["eas-cli"],
            vec!["eas-cli", "frobnicate"],
            vec!["eas-cli", "login", "--email", "alice@example.com"],
            vec!["eas-cli", "search", "   "],
            vec!["eas-cli", "send", "--subject", "s"],
        ] {
            let err = parse(&args).expect_err("usage error");
            assert_eq!(err.exit_code(), 2, "args={args:?}: {err}");
        }
    }
    #[test]
    fn send_accepts_hyphen_leading_values_and_pfx_pass_stdin() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "-odd@example.com",
            "--cc",
            "--cc@example.com",
            "--bcc",
            "--hidden@example.com",
            "--subject",
            "--subject text",
            "--body",
            "---body starts with dashes",
            "--attach",
            "-note.txt",
            "--pfx",
            "-identity.p12",
            "--pfx-pass-stdin",
        ])
        .expect("parse send with hyphen-leading values");
        match cli.command {
            Command::Send {
                to,
                cc,
                bcc,
                subject,
                body,
                attach,
                pfx,
                pfx_pass_stdin,
                ..
            } => {
                assert_eq!(to, Some(vec!["-odd@example.com".to_string()]));
                assert_eq!(cc, Some(vec!["--cc@example.com".to_string()]));
                assert_eq!(bcc, vec!["--hidden@example.com".to_string()]);
                assert_eq!(subject.as_deref(), Some("--subject text"));
                assert_eq!(body.as_deref(), Some("---body starts with dashes"));
                assert_eq!(attach, vec![PathBuf::from("-note.txt")]);
                assert_eq!(pfx, Some(PathBuf::from("-identity.p12")));
                assert!(pfx_pass_stdin);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&[
            "eas-cli",
            "send",
            "--to",
            "bob@example.com",
            "--subject",
            "s",
            "--body-file",
            "-body.txt",
            "--dry-run",
        ])
        .expect("parse send body-file with hyphen path");
        match cli.command {
            Command::Send { body_file, .. } => {
                assert_eq!(body_file, Some(PathBuf::from("-body.txt")));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn draft_commands_accept_hyphen_leading_values_and_local_flag() {
        let cli = parse(&[
            "eas-cli",
            "draft",
            "new",
            "--to",
            "-odd@example.com",
            "--cc",
            "--cc@example.com",
            "--subject",
            "--draft subject",
            "--body",
            "---draft body",
            "--attach",
            "-draft.txt",
        ])
        .expect("parse draft new hyphen values");
        match cli.command {
            Command::Draft {
                action:
                    DraftAction::New {
                        to,
                        cc,
                        subject,
                        body,
                        attach,
                        ..
                    },
            } => {
                assert_eq!(to, Some(vec!["-odd@example.com".to_string()]));
                assert_eq!(cc, Some(vec!["--cc@example.com".to_string()]));
                assert_eq!(subject.as_deref(), Some("--draft subject"));
                assert_eq!(body.as_deref(), Some("---draft body"));
                assert_eq!(attach, vec![PathBuf::from("-draft.txt")]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&[
            "eas-cli",
            "draft",
            "edit",
            "1",
            "--to",
            "--to@example.com",
            "--subject",
            "--edited subject",
            "--body",
            "---edited body",
            "--attach",
            "-edited.txt",
        ])
        .expect("parse draft edit hyphen values");
        match cli.command {
            Command::Draft {
                action:
                    DraftAction::Edit {
                        to,
                        subject,
                        body,
                        attach,
                        ..
                    },
            } => {
                assert_eq!(to, Some(vec!["--to@example.com".to_string()]));
                assert_eq!(subject.as_deref(), Some("--edited subject"));
                assert_eq!(body.as_deref(), Some("---edited body"));
                assert_eq!(attach, vec![PathBuf::from("-edited.txt")]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&[
            "eas-cli",
            "draft",
            "send",
            "1",
            "--bcc",
            "--hidden@example.com",
            "--pfx",
            "-identity.p12",
            "--pfx-pass-stdin",
            "--dry-run",
        ])
        .expect("parse draft send hyphen values");
        match cli.command {
            Command::Draft {
                action:
                    DraftAction::Send {
                        bcc,
                        pfx,
                        pfx_pass_stdin,
                        dry_run,
                        ..
                    },
            } => {
                assert_eq!(bcc, vec!["--hidden@example.com".to_string()]);
                assert_eq!(pfx, Some(PathBuf::from("-identity.p12")));
                assert!(pfx_pass_stdin);
                assert!(dry_run);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&["eas-cli", "draft", "delete", "2:old", "--id", "--local"])
            .expect("parse draft delete --local");
        match cli.command {
            Command::Draft {
                action:
                    DraftAction::Delete {
                        target,
                        by_id,
                        local,
                    },
            } => {
                assert_eq!(target, "2:old");
                assert!(by_id);
                assert!(local);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn send_eml_parses_exempts_required_fields_and_rejects_conflicts() {
        let cli = parse(&[
            "eas-cli",
            "send",
            "--eml",
            "msg.eml",
            "--fix-from",
            "--dry-run",
            "--no-save-sent",
        ])
        .expect("parse send --eml");
        match cli.command {
            Command::Send {
                eml,
                fix_from,
                dry_run,
                no_save_sent,
                subject,
                body,
                body_file,
                to,
                cc,
                bcc,
                ..
            } => {
                assert_eq!(eml, Some(PathBuf::from("msg.eml")));
                assert!(fix_from);
                assert!(dry_run);
                assert!(no_save_sent);
                assert!(subject.is_none());
                assert!(body.is_none());
                assert!(body_file.is_none());
                assert!(to.is_none());
                assert!(cc.is_none());
                assert!(bcc.is_empty());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&["eas-cli", "send", "--eml", "msg.eml"])
            .expect("parse send --eml without fix-from");
        match cli.command {
            Command::Send { eml, fix_from, .. } => {
                assert_eq!(eml, Some(PathBuf::from("msg.eml")));
                assert!(!fix_from);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        for extra in [
            vec!["--to", "bob@example.com"],
            vec!["--cc", "bob@example.com"],
            vec!["--bcc", "hidden@example.com"],
            vec!["--subject", "s"],
            vec!["--reply-to", "1"],
            vec!["--all"],
            vec!["--no-quote"],
            vec!["--body", "x"],
            vec!["--body-file", "x"],
            vec!["--html"],
            vec!["--attach", "x"],
            vec!["--sign"],
            vec!["--encrypt"],
            vec!["--pfx", "id.p12"],
            vec!["--pfx-pass-stdin"],
        ] {
            let mut args = vec!["eas-cli", "send", "--eml", "msg.eml"];
            args.extend(extra.iter().copied());
            assert!(parse(&args).is_err(), "--eml must conflict with {extra:?}");
        }

        assert!(
            parse(&[
                "eas-cli",
                "send",
                "--fix-from",
                "--to",
                "bob@example.com",
                "--subject",
                "s",
                "--body",
                "b"
            ])
            .is_err(),
            "--fix-from requires --eml"
        );
    }

    #[test]
    fn draft_import_parses_file_and_fix_from() {
        let cli =
            parse(&["eas-cli", "draft", "import", "message.eml"]).expect("parse draft import");
        match cli.command {
            Command::Draft {
                action: DraftAction::Import { file, fix_from },
            } => {
                assert_eq!(file, PathBuf::from("message.eml"));
                assert!(!fix_from);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&["eas-cli", "draft", "import", "-", "--fix-from"])
            .expect("parse draft import - and --fix-from");
        match cli.command {
            Command::Draft {
                action: DraftAction::Import { file, fix_from },
            } => {
                assert_eq!(file, PathBuf::from("-"));
                assert!(fix_from);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }
}
