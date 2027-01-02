use anyhow::Result;
use clap::{Parser, Subcommand};
use std::sync::Arc;

mod agents;
mod apply_patch;
mod approve;
mod audit;
mod channel;
mod checkpoint;
mod compact;
mod builtin_skills;
mod config;
mod cron;
mod ctxplan;
mod dashboard;
mod env;
mod link;
mod remote_chat;
mod totp;
mod exec;
mod evidence;
mod execpolicy;
mod gate;
mod incidents;
mod lessons;
mod mcp;
mod outbox;
mod ctrlframe;
mod memory;
mod native_tools;
mod model;
mod plugins;
mod profile;
mod qqbind;
mod review;
mod sandbox;
mod service;
mod supervise;
mod skills;
mod snapshot;
mod goals;
mod progress;
mod steer;
mod store;
mod subagents;
mod threat;
mod update;
mod tools;

#[derive(Subcommand)]
enum QqCmd {
    /// 扫码绑定 QQ 机器人（手机 QQ 打开链接授权，凭据自动写入 config.toml）
    Bind,
}

#[derive(Subcommand)]
enum WeixinCmd {
    /// 扫码绑定个人微信（微信 ClawBot 官方通道）：打印链接，手机微信打开确认
    Login,
}

/// 收到 SIGTERM/SIGINT 后置位：通道循环停止接新消息，等在途本轮把回复发完再退出
static SHUTDOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 处理回复里的 /goal 结束标记：剥掉标记行；目标 active 时按标记改状态并解除武装。返回给用户看的文本。
fn apply_goal_markers(store: &store::Store, session: &str, reply: String) -> String {
    let (body, end) = crate::goals::strip_end_markers(&reply);
    let some_end = end;
    if let Some(e) = &some_end {
        if matches!(store.goal_get(session), Ok(Some((_, ref st, _, _))) if st == "active") {
            match e {
                crate::goals::GoalEnd::Complete => {
                    let _ = store.goal_set_state(session, "complete");
                }
                crate::goals::GoalEnd::Blocked(_) => {
                    let _ = store.goal_set_state(session, "blocked");
                }
            }
            crate::goals::disarm(session);
            tracing::info!(%session, end = ?e, "目标结束标记：状态已更新并解除武装");
        }
    }
    if body.trim().is_empty() && some_end.is_some() {
        return match some_end {
            Some(crate::goals::GoalEnd::Complete) => "✅ 目标已完成。".to_string(),
            Some(crate::goals::GoalEnd::Blocked(r)) if !r.is_empty() => format!("（目标已阻塞：{r}）"),
            _ => "（目标已阻塞）".to_string(),
        };
    }
    body
}

/// 起一轮 /goal 自动续跑（无审批通道）。返回本轮要发给用户的文本；不该继续时返回 None。
async fn goal_round_turn(cfg: &Arc<config::Config>, session: &str) -> Option<String> {
    let store = store::Store::open(&cfg.db_path()).ok()?;
    let (text, state, rounds, _) = match store.goal_get(session) {
        Ok(Some(g)) => g,
        _ => return None,
    };
    if state != "active" || !crate::goals::is_armed(session) {
        return None;
    }
    let cap = cfg.goal_max_rounds.unwrap_or(crate::goals::DEFAULT_MAX_ROUNDS);
    if rounds as usize >= cap {
        let _ = store.goal_set_state(session, "blocked");
        crate::goals::disarm(session);
        tracing::warn!(%session, rounds, cap, "/goal 达到轮数上限，停止自动续跑");
        return Some(format!(
            "⛔ 目标达到自动续跑上限（{cap} 轮）已停止。发 /goal resume 重新武装（轮数清零）或 /goal <新目标>。"
        ));
    }
    let round = match store.goal_bump_round(session) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(%session, "goal bump_round 失败: {e}");
            return None;
        }
    };
    let prompt = crate::goals::round_prompt(&text, round, cap);
    let reg = match tools::ToolRegistry::discover(&cfg.tools_dir()) {
        Ok(r) => r,
        Err(e) => return Some(format!("（目标续跑失败: 工具加载错误 {e}）")),
    };
    let outbox = std::sync::Mutex::new(Vec::new());
    let bg_jobs = std::sync::Mutex::new(Vec::new());
    let agent = agents::Agent {
        cfg,
        store: &store,
        tools: &reg,
        outbox: &outbox,
        bg_jobs: &bg_jobs,
        selfheal: false, observer: None,
        approve: None,
    };
    tracing::info!(%session, round, cap, "/goal 自动续跑第 {round} 轮");
    let reply = match agent.run(session, &prompt).await {
        Ok(r) => r,
        Err(e) => {
            let _ = store.goal_set_state(session, "paused");
            crate::goals::disarm(session);
            return Some(format!("（目标续跑遇到错误，已暂停：{e}；发 /goal resume 重试）"));
        }
    };
    let reply = apply_goal_markers(&store, session, reply);
    if reply.trim().is_empty() {
        None
    } else {
        Some(reply)
    }
}

async fn shutdown_requested() {
    while !SHUTDOWN.load(std::sync::atomic::Ordering::SeqCst) {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    }
}

/// 装 SIGTERM/SIGINT 处理器（优雅退出：不打断在途回复）
fn install_shutdown_signal() {
    tokio::spawn(async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
                (Ok(mut t), Ok(mut i)) => {
                    tokio::select! {
                        _ = t.recv() => {}
                        _ = i.recv() => {}
                    }
                }
                _ => {
                    let _ = tokio::signal::ctrl_c().await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        SHUTDOWN.store(true, std::sync::atomic::Ordering::SeqCst);
        tracing::info!("收到退出信号：等在途本轮结束后退出（不再接新消息）");
    });
}

#[derive(Subcommand)]
enum ApproveCmd {
    /// 列出「始终允许」白名单（工具级 + 规则级）
    List,
    /// 从白名单移除（之后该工具会重新弹审批）
    Rm { tool: String },
    /// 移除规则白名单条目（按 key 精确或子串匹配）
    RuleRm { key: String },
}

/// `lyzbot totp` 子命令
#[derive(Debug, Clone, Subcommand)]
enum TotpCmd {
    /// 生成虚拟 MFA 密钥：之后进入 dashboard 页面 / 开新远程会话（/ 写操作若开启）要 6 位验证码。
    /// 已有密钥时拒绝覆盖（防误重设/被静默重置）；确认重设加 --force（会记审计 totp_reset）
    Init {
        /// 覆盖已有密钥（旧验证器里的码全部失效，需重新录入）
        #[arg(long)]
        force: bool,
    },
    /// 把旧的明文 secret 文件原地加密（AES-256-GCM；幂等，已加密则无操作）
    Encrypt,
    /// 校验一次验证码（会记入已用，防重放）
    Verify { code: String },
}

/// `lyzbot token` 子命令
#[derive(Debug, Clone, Subcommand)]
enum TokenCmd {
    /// 轮换 dashboard token（覆盖写 <data_dir>/dashboard_token；重启 dashboard 生效，旧 cookie 全失效）
    Rotate,
}

#[derive(Subcommand)]
enum CronCmd {
    /// 列出定时任务
    List,
    /// 添加定时任务：expr 是 5 字段 cron（分 时 日 月 周，本地时间），target 形如 qq:c2c:<openid> / qq:group:<gid> / wecom:single:<userid> / wecom:group:<chatid>，或 local（只写本地文件）
    Add {
        expr: String,
        prompt: String,
        target: String,
        /// 可选：<data_dir>/scripts/ 下的脚本相对名；触发时先跑脚本，stdout 送进 prompt
        #[arg(long, default_value = "")]
        script: String,
        /// 自愈模式：注入自愈合同 + 工具白名单门禁 + 要求修复后挂验证任务
        #[arg(long)]
        selfheal: bool,
    },
    /// 删除定时任务
    Rm { id: i64 },
    /// 启用定时任务
    Enable { id: i64 },
    /// 停用定时任务
    Disable { id: i64 },
    /// 立刻执行一次该定时任务（不等待到点；输出打印到 stdout）
    Run { id: i64 },
}

#[derive(Subcommand)]
enum SnapshotCmd {
    /// 列出快照（新 → 旧）
    List,
    /// 恢复快照（不给 ts = 最新一份）
    Restore { ts: Option<String> },
}

#[derive(Subcommand)]
enum CheckpointCmd {
    /// 列出整树检查点（新 → 旧）
    List,
    /// 恢复指定检查点
    Restore { ts: String },
}

#[derive(Parser)]
#[command(
    name = "lyzbot",
    version,
    long_version = concat!(env!("CARGO_PKG_VERSION"), " (git ", env!("LYZBOT_GIT_SHA"), ")"),
    about = "轻量 Rust agent harness（QQ 通道）"
)]
struct Cli {
    /// profile 名：数据隔离到 ~/.lyzbot/profiles/<name>（不设=用粘性默认 `lyzbot profile use`，再否则 default 即 ~/.lyzbot）。也可用环境变量 LYZBOT_PROFILE
    #[arg(long, short = 'p', global = true)]
    profile: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 起 QQ 通道（常驻）；qq bind = 扫码绑定机器人凭据
    Qq {
        #[command(subcommand)]
        sub: Option<QqCmd>,
    },
    /// 起企业微信「智能机器人」长连接通道（常驻）
    Wecom,
    /// 起个人微信 ClawBot 官方通道（常驻）；weixin login = 扫码绑定
    Weixin {
        #[command(subcommand)]
        sub: Option<WeixinCmd>,
    },
    /// 本地调试：直接对话
    Chat { prompt: String },
    /// 初始化 ~/.lyzbot 目录与示例配置
    Init,
    /// 列出工具
    Tools,
    /// 列出插件包（<数据目录>/plugins/<name>/{tools,hooks,skills,prompts}）
    Plugins,
    /// 查看记忆（memory/user 双库）；--delete <id或子串> 删除；--move <id> <store> 挪库；--replace <id> <text> 改内容
    Memory {
        #[arg(long)]
        delete: Option<String>,
        #[arg(long, num_args = 2, value_names = ["ID", "STORE"])]
        move_: Option<Vec<String>>,
        #[arg(long, num_args = 2, value_names = ["ID", "TEXT"])]
        replace: Option<Vec<String>>,
    },
    /// 加一条记忆（--store user 存用户画像；默认 memory）
    Remember {
        text: String,
        #[arg(long, default_value = "memory")]
        store: String,
    },
    /// 查询 DeepSeek 账户余额（GET /user/balance）
    Balance,
    /// 列出模型（GET /models）
    Models,
    /// 导出整个会话（markdown；--json 出 JSON；--out 写文件）
    Export {
        /// 会话 key（如 local / qq:c2c:<openid>）
        session: String,
        #[arg(long)]
        json: bool,
        /// 写到文件而不是 stdout
        #[arg(long)]
        out: Option<String>,
    },
    /// 文件写前快照：list 列出快照；restore [ts] 恢复（不给 ts = 最新一份）
    Snapshot {
        #[command(subcommand)]
        sub: SnapshotCmd,
    },
    /// 整树检查点（删除类 terminal 命令前的影子快照）：list 列出；restore <ts> 恢复
    Checkpoint {
        #[command(subcommand)]
        sub: CheckpointCmd,
    },
    /// 查看 token 用量统计（按天+会话）
    Usage,
    /// 列出历史会话（消息数/最后时间）
    Sessions,
    /// 体检：配置 / 数据库完整性与 schema 版本 / 空闲页 / 工具 JSON / 技能 / 插件 一览
    Doctor,
    /// 维护数据库：integrity_check + VACUUM 回收已释放页（建议先停 lyzbot 服务再跑）
    Optimize,
    /// 定时任务管理（cron 表）
    Cron {
        #[command(subcommand)]
        sub: CronCmd,
    },
    /// 审批「始终允许」白名单管理
    Approve {
        #[command(subcommand)]
        sub: ApproveCmd,
    },
    /// 虚拟 MFA（TOTP）：init 生成密钥（启用后开远程对话新会话要 6 位验证码）；verify 测试验证码
    Totp {
        #[command(subcommand)]
        sub: TotpCmd,
    },
    /// dashboard 登录 token 管理：rotate 换新 token（重启 dashboard 生效，旧 cookie 全失效）
    Token {
        #[command(subcommand)]
        sub: TokenCmd,
    },
    /// macOS LaunchAgent / Linux systemd --user 常驻服务管理（install / uninstall / status / logs）
    Service {
        #[command(subcommand)]
        sub: ServiceCmd,
    },
    /// 多角色进程监督器（跨平台，无需管理员）：拉起并守护 serve/qq/wecom/weixin，
    /// 异常退出自动重启+日志+事件；子命令 run(默认)/start/stop/restart/status
    Supervise {
        #[command(subcommand)]
        sub: Option<SuperviseCmd>,
    },
    /// 故障记录（panic / crash-loop / spawn-fail）：按指纹聚合；--json 输出原始 JSON
    Incidents {
        /// 只看最近 N 天（0 = 全部）
        #[arg(long, default_value_t = 7)]
        days: u64,
        /// 输出 JSON（给脚本/导出用）
        #[arg(long)]
        json: bool,
    },
    /// 经验教训（踩坑的经过+分析，跨集群共享的故障志）；--json 输出原始 JSON
    Lessons {
        /// 只看最近 N 天（0 = 全部）
        #[arg(long, default_value_t = 30)]
        days: u64,
        /// 输出 JSON（给脚本/导出用）
        #[arg(long)]
        json: bool,
        /// 半自动草稿：聚合近期 incidents + 失败工具调用 → 调模型写草稿 lesson（status=open, tag=auto-draft）
        #[arg(long)]
        draft: bool,
        /// 草稿与已有 lesson 同 title 时也覆盖（默认跳过已有）
        #[arg(long)]
        force: bool,
        /// 安装每天 09:00 的 lessons 草稿定时任务（systemd user timer / LaunchAgent / 计划任务，幂等）
        #[arg(long)]
        install_timer: bool,
    },
    /// 紧急暂停：停止 cron dispatch 与新消息轮次（写 <data_dir>/PAUSED，不杀进程）
    Pause {
        /// 可选：记录暂停原因
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// 取消暂停（删除 <data_dir>/PAUSED 标记）
    Resume,
    /// 状态一览：配置 / 模型 / 通道 / 会话与 cron 计数 / 工具技能 / 常驻服务 / 是否暂停
    Status,
    /// 自检版本 + 自升级（消费 GitHub Release；默认只查不装）
    Update {
        /// 只检查有没有新版（有新版退出码 3；适合脚本）
        #[arg(long)]
        check: bool,
        /// 不交互确认，直接安装
        #[arg(long)]
        yes: bool,
        /// 安装指定版本（如 0.5.10，可降级）
        #[arg(long)]
        version: Option<String>,
        /// 回滚到上一个版本（<exe>.prev）
        #[arg(long)]
        rollback: bool,
    },
    /// 技能生命周期维护（curator）：status | run [--apply] | archive <名> | restore <名> | pin/unpin <名> | adopt <名|--all> | ledger | backup | rollback <ts>
    Curator {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Web 控制台：概览/会话/用量/Cron/记忆/日志/子代理；默认只读（P0）
    /// --allow-write 开 pause/resume、cron 启停、记忆编辑（P1，POST 需 X-Requested-With 头防 CSRF）
    /// --all 可查看其他 profile（P2，?profile= 参数）
    /// --nodes 联机只读看其它服务器（P3，nodes.toml 登记远端 dashboard，?node= 代理）
    Dashboard {
        /// 监听地址（默认仅本机 127.0.0.1:8787；非回环地址需 --insecure-plain-http 才放行）
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: String,
        /// 开启写操作（pause/resume、cron 启停、记忆编辑）
        #[arg(long)]
        allow_write: bool,
        /// 列出并可查看全部 profile（默认只看当前）
        #[arg(long)]
        all: bool,
        /// 联机节点注册表（默认读 <data_dir>/nodes.toml；给了路径必须存在且合法）
        #[arg(long, default_value = "")]
        nodes: String,
        /// 明确接受明文 HTTP 的非回环绑定（默认拒绝非 127.0.0.1 监听，防 token 明文过网）
        #[arg(long)]
        insecure_plain_http: bool,
        /// 允许集群 token 读取敏感端点（聊天正文 /api/sessions/<k>/messages、记忆 /api/memory、日志 /api/logs）；默认关闭（仅元数据）
        #[arg(long)]
        cluster_share_content: bool,
        /// 组网链路监听（hub 侧）：TLS1.3 长连接入口，如 0.0.0.0:8788；内网节点用 --link-to 主动连进来
        #[arg(long, default_value = "")]
        link_listen: String,
        /// 组网链路（客户端侧）：主动连 hub，如 hub.example.com:8788（配合 --link-name；断线自动重连）
        #[arg(long, default_value = "")]
        link_to: String,
        /// 本节点在集群里的名字（--link-to 必填，[A-Za-z0-9_-]{1,32}，不能叫 local/hub）
        #[arg(long, default_value = "")]
        link_name: String,
        /// 链路鉴权 token（默认取 nodes.toml 的 cluster_token；两端必须一致且 >=16 字符）
        #[arg(long, default_value = "")]
        link_token: String,
        /// 固定 hub 证书 SHA-256 指纹（hex，hub 启动时打印）；不给则 TOFU 首次记住并落盘 link_pin.txt
        #[arg(long, default_value = "")]
        link_pin: String,
    },
    /// 只读节点 API（服务端角色，无 Web UI）：dashboards/其它节点经 HTTP 拉取本机只读数据；
    /// 每个 lyzbot 可同时当服务端（serve 或 dashboard）和客户端（dashboard 带 nodes.toml）
    Serve {
        /// 监听地址（默认仅本机 127.0.0.1:8787；非回环地址需 --insecure-plain-http 才放行）
        #[arg(long, default_value = "127.0.0.1:8787")]
        bind: String,
        /// 列出并可查看全部 profile（默认只看当前）
        #[arg(long)]
        all: bool,
        /// 联机节点注册表（默认读 <data_dir>/nodes.toml；顶层 cluster_token 为集群只读共享 token）
        #[arg(long, default_value = "")]
        nodes: String,
        /// 明确接受明文 HTTP 的非回环绑定（默认拒绝非 127.0.0.1 监听，防 token 明文过网）
        #[arg(long)]
        insecure_plain_http: bool,
        /// 允许集群 token 读取敏感端点（聊天正文 /api/sessions/<k>/messages、记忆 /api/memory、日志 /api/logs）；默认关闭（仅元数据）
        #[arg(long)]
        cluster_share_content: bool,
        /// 组网链路监听（hub 侧）：TLS1.3 长连接入口，如 0.0.0.0:8788；内网节点用 --link-to 主动连进来
        #[arg(long, default_value = "")]
        link_listen: String,
        /// 组网链路（客户端侧）：主动连 hub，如 hub.example.com:8788（配合 --link-name；断线自动重连）
        #[arg(long, default_value = "")]
        link_to: String,
        /// 本节点在集群里的名字（--link-to 必填，[A-Za-z0-9_-]{1,32}，不能叫 local/hub）
        #[arg(long, default_value = "")]
        link_name: String,
        /// 链路鉴权 token（默认取 nodes.toml 的 cluster_token；两端必须一致且 >=16 字符）
        #[arg(long, default_value = "")]
        link_token: String,
        /// 固定 hub 证书 SHA-256 指纹（hex，hub 启动时打印）；不给则 TOFU 首次记住并落盘 link_pin.txt
        #[arg(long, default_value = "")]
        link_pin: String,
    },
    /// profile 管理（学 Hermes multi-profile：profile = 独立数据目录 ~/.lyzbot/profiles/<name>）
    Profile {
        #[command(subcommand)]
        sub: ProfileCmd,
    },
}

#[derive(Subcommand)]
enum ProfileCmd {
    /// 列出全部 profile（当前/粘性默认/模型/通道/数据库 + 同名通道凭据冲突警告）
    List,
    /// 查看一个 profile 的详情
    Show { name: String },
    /// 新建 profile：默认空白（继承当前 profile 的模型与 API key，剥离通道凭据）；
    /// --clone 复制 soul.md/skills/plugins；--clone-all 全量复制（不含会话/登录态/浏览器缓存）
    Create {
        name: String,
        /// 复制源 profile 的 soul.md、skills/、plugins/
        #[arg(long)]
        clone: bool,
        /// 全量复制（排除 lyzbot.db 会话/登录态/浏览器缓存/备份等运行态）
        #[arg(long)]
        clone_all: bool,
        /// 指定克隆来源 profile（隐含 --clone；默认取当前生效 profile）
        #[arg(long, default_value = "")]
        clone_from: String,
        /// 克隆时保留源 profile 的通道凭据段（默认剥离；同一 bot 两个 profile 会互相踢）
        #[arg(long)]
        clone_channels: bool,
        /// 不继承任何凭据（api_key 等清空；不可与克隆同用）
        #[arg(long)]
        no_credentials: bool,
        /// 不生成命令别名
        #[arg(long)]
        no_alias: bool,
        /// profile 描述（写 profile.toml，供编排器按角色路由）
        #[arg(long, default_value = "")]
        description: String,
    },
    /// 读/设 profile 描述（给编排器按角色路由；空 text = 查看）
    Describe {
        name: String,
        /// 描述文字（多词可空格分隔；传空字符串清除）
        text: Vec<String>,
    },
    /// 命令别名管理：list / add <别名> <profile> / remove <别名>
    Alias {
        #[command(subcommand)]
        sub: AliasCmd,
    },
    /// 设为粘性默认（等同 kubectl use-context：之后不带 --profile 的命令都作用于它；`profile use default` 取消）
    Use { name: String },
    /// 改名（数据目录 + 命令别名 + 粘性默认一起改）
    Rename { old: String, new: String },
    /// 删除 profile（数据目录 + 命令别名；被常驻服务引用时拒绝）
    Delete {
        name: String,
        /// 确认删除（不加只提示将删什么）
        #[arg(long)]
        yes: bool,
    },
    /// 导出 profile 为 tar.gz（人设/技能/插件/脚本/配置；凭据清空，不含会话/cron/登录态）
    Export {
        name: String,
        /// 输出路径（默认 <base>/profile-exports/<name>-<UTC时间戳>.tar.gz）
        #[arg(short, long)]
        out: Option<String>,
    },
    /// 从 tar.gz 导入为新 profile
    Import {
        archive: String,
        /// 导入后的 profile 名（默认取档案顶层目录名）
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum AliasCmd {
    /// 列出别名 → profile 映射
    List,
    /// 创建/覆盖别名：<别名> 执行时进入 <profile>
    Add { alias: String, profile: String },
    /// 删除一个别名 wrapper（仅 lyzbot 生成的可删）
    Remove { alias: String },
}

#[derive(Subcommand)]
enum ServiceCmd {
    /// 安装并启动常驻服务：macOS=~/Library/LaunchAgents/com.lyzbot.<name>.plist（launchctl）；Linux=~/.config/systemd/user/lyzbot-<name>.service（systemctl --user）
    Install {
        /// 通道：qq / wecom / weixin
        #[arg(long, default_value = "wecom")]
        channel: String,
        /// profile 名（默认 default；非 default 时 service 名默认 <channel>-<profile>）
        #[arg(long, default_value = "")]
        profile: String,
        /// 自定义服务名（label = com.lyzbot.<name>）
        #[arg(long)]
        name: Option<String>,
    },
    /// 停止并删除 LaunchAgent（保留日志）
    Uninstall {
        #[arg(long, default_value = "wecom")]
        name: String,
    },
    /// 查看 LaunchAgent 状态（不给 --name 则列出全部 com.lyzbot.*）
    Status {
        #[arg(long)]
        name: Option<String>,
    },
    /// 看 stdout/stderr 日志尾部
    Logs {
        #[arg(long, default_value = "wecom")]
        name: String,
        #[arg(long, default_value_t = 60)]
        lines: usize,
    },
}

/// `lyzbot supervise` 子命令
#[derive(Subcommand)]
enum SuperviseCmd {
    /// 前台运行监督器（默认；任务计划/常驻直接用它）
    Run,
    /// 分离启动监督器（后台无窗口；升级脚本/开机项用）
    Start,
    /// 让监督器停掉全部子进程并退出
    Stop,
    /// 让监督器重启全部子进程（升级换 exe 后生效，不动 supervisor 自身）
    Restart,
    /// 查看监督器与各角色状态 + 最近事件
    Status,
}

/// `init` 写的默认 soul.md 模板：只放稳定人设（身份/称呼/语气/边界）。
/// 通道格式、工具用法、诚实与审批规则由 system prompt 负责，这里别重复（会分叉）。
const DEFAULT_SOUL: &str = r#"# soul.md — 人设与语气（改本文件即时生效，不用重启）

你是用户的个人助手：直接、务实、不客套。

## 语气
- 称呼用户「你」。
- 先动手把事做完，再给结论：关键数字 + 一句原因，不铺陈过程。
- 拿不准就直说不确定。

## 边界
- 能确定的直接做；真需要用户定夺（二选一 / 多选 / 有代价）才用 ask_user 发 ❓ 选择题。
- 删除、花钱、对外发送（消息 / 邮件 / 上传 / 发布）之前先确认。
- 不在回复里透露凭据、密钥、私人配置。
"#;

/// `init` 写的示例 execpolicy.rules（全注释，去掉行首 # 生效）
const DEFAULT_EXECPOLICY: &str = r#"# execpolicy.rules — 终端命令审批策略（学 Codex execpolicy；改文件即时生效，无需重启）
# 每行一条： allow|prompt|forbidden <token...> [ | 原因 ]
#   - token 按顺序匹配命令开头（前缀）；* 匹配任意单个 token；# 开头是注释
#   - 命令按 && || ; | 换行 分段，每段单独匹配：
#       任一段 forbidden → 拒绝；否则任一段 prompt → 需确认；
#       所有段都被 allow 覆盖才自动放行；有任一段没覆盖 → 走原有审批流程（不会因前半段白名单放行拼接命令）
#   - 沙箱档 sandbox = "read-only"（config.toml 顶层）时：写文件工具被拒，命令必须在下面有 allow 才会自动放行
#
# 示例（去掉行首 # 生效）：
# allow git status
# allow git log
# allow ls
# allow cat
# prompt rm | 删除文件需要确认
# prompt systemctl
# forbidden rm -rf / | 禁止删除根目录
# forbidden mkfs
"#;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("lyzbot=info")),
        )
        .init();

    install_shutdown_signal();
    incidents::install_panic_hook();
    let cli = Cli::parse();
    if let Some(p) = &cli.profile {
        config::set_profile(p);
    }
    if !config::profile().is_empty() {
        tracing::info!(profile = %config::profile(), dir = %config::data_dir().display(), "使用 profile");
    }
    // 技能 curator 自动巡检（节流：默认 7 天跑一次；只标 stale / 归档 agent 创建的长期闲置技能，可 restore）
    if !matches!(&cli.cmd, Cmd::Curator { .. } | Cmd::Profile { .. }) {
        if let Ok(c) = config::Config::load() {
            let pol = skills::CuratorPolicy::from_cfg(c.curator.as_ref());
            if let Some(rep) = skills::curator_maybe_tick(&c.skills_dir(), &pol) {
                tracing::info!("技能 curator 自动巡检:\n{rep}");
            }
        }
    }
    // 内置技能播种（按当前 OS，幂等；见 builtin_skills 模块注释）
    if !matches!(&cli.cmd, Cmd::Profile { .. }) && std::env::var_os("LYZBOT_NO_BUILTIN_SKILLS").is_none() {
        let dir = config::Config::load()
            .map(|c| c.skills_dir())
            .unwrap_or_else(|_| config::data_dir().join("skills"));
        if dir.parent().map(|p| p.is_dir()).unwrap_or(false) {
            if let Some(rep) = builtin_skills::ensure(&dir) {
                tracing::info!("内置技能播种:\n{rep}");
            }
        }
    }
    match cli.cmd {
        Cmd::Init => {
            let dir = config::data_dir();
            std::fs::create_dir_all(dir.join("tools"))?;
            std::fs::create_dir_all(dir.join("skills"))?;
            // 默认人设模板（只在不存在时写，不覆盖用户改过的）
            let soul_path = dir.join("soul.md");
            if !soul_path.exists() {
                std::fs::write(&soul_path, DEFAULT_SOUL)?;
                println!("已写默认人设 {}", soul_path.display());
            } else {
                println!("人设已存在 {}", soul_path.display());
            }
            // 示例命令策略（全注释，不改变行为；去掉行首 # 生效，改文件即时读取）
            let ep_path = dir.join("execpolicy.rules");
            if !ep_path.exists() {
                std::fs::write(&ep_path, DEFAULT_EXECPOLICY)?;
                println!("已写示例命令策略 {}", ep_path.display());
            }
            let cfg_path = config::Config::path();
            if !cfg_path.exists() {
                let example = r#"# lyzbot 配置
[model]
api_base = "https://api.deepseek.com/v1"   # 任何 OpenAI 兼容端点
api_key  = "sk-..."
model    = "deepseek-flash"                # DeepSeek 默认用 deepseek-flash（思考模型）
reasoning_effort = "low"                   # 思考强度: none/low/high/max（默认 low）

[qq]
app_id = "你的QQ机器人 AppID"
client_secret = "你的 QQ 机器人 ClientSecret"
"#;
                std::fs::write(&cfg_path, example)?;
                println!("已写示例配置 {}", cfg_path.display());
            } else {
                println!("配置已存在 {}", cfg_path.display());
            }
            println!("目录: {}", dir.display());
        }
        Cmd::Tools => {
            let cfg = config::Config::load()?;
            let reg = tools::ToolRegistry::discover(&cfg.tools_dir())?;
            if reg.defs.is_empty() {
                println!("还没有工具（往 {} 里放 <name>.json）", cfg.tools_dir().display());
            }
            for d in &reg.defs {
                println!("{}: {}", d.name, d.description);
            }
        }
        Cmd::Plugins => {
            let base = config::data_dir();
            let list = plugins::scan(&base);
            if list.is_empty() {
                println!("还没有插件包（目录格式: {}/plugins/<name>/{{tools,hooks,skills,prompts}}）", base.display());
            }
            for (name, p, enabled) in list {
                let cnt = |rel: &str| -> Option<usize> {
                    let d = p.join(rel);
                    if !d.is_dir() {
                        return None;
                    }
                    Some(std::fs::read_dir(&d).map(|r| r.flatten().count()).unwrap_or(0))
                };
                let parts: Vec<String> = [
                    ("tools", cnt("tools")),
                    ("skills", cnt("skills")),
                    ("prompts", cnt("prompts")),
                    ("hooks/before_prompt", cnt("hooks/before_prompt")),
                    ("hooks/after_tool", cnt("hooks/after_tool")),
                    ("hooks/before_compact", cnt("hooks/before_compact")),
                    ("hooks/before_model", cnt("hooks/before_model")),
                    ("hooks/approve", cnt("hooks/approve")),
                    ("hooks/compact", cnt("hooks/compact")),
                ]
                .iter()
                .filter_map(|(k, v)| v.map(|n| format!("{k}:{n}")))
                .collect();
                println!(
                    "{} {}  [{}]  ({})",
                    if enabled { "✅" } else { "⛔️" },
                    name,
                    parts.join(" "),
                    p.display()
                );
            }
        }
        Cmd::Memory { delete, move_, replace } => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            if let Some(spec) = delete {
                let removed = memory::forget(&store, None, &spec)?;
                if removed.is_empty() {
                    println!("没有找到匹配「{spec}」的记忆");
                } else {
                    println!("已删除 {} 条:", removed.len());
                    for c in removed {
                        println!("- {c}");
                    }
                }
            } else if let Some(v) = move_ {
                let id: i64 = v[0].parse().map_err(|_| anyhow::anyhow!("id 需为数字"))?;
                let which = memory::norm_store(&v[1]).map_err(|e| anyhow::anyhow!(e))?;
                match store.move_memory_store(id, which)? {
                    Some((c, old)) => println!("已挪库 [{id}] {old} -> {which}: {c}"),
                    None => println!("没有 id={id} 的记忆"),
                }
            } else if let Some(v) = replace {
                let id: i64 = v[0].parse().map_err(|_| anyhow::anyhow!("id 需为数字"))?;
                match store.update_memory_content(id, &v[1])? {
                    Some(old) => println!("已替换 [{id}]: {old} -> {}", v[1]),
                    None => println!("没有 id={id} 的记忆"),
                }
            } else {
                let b_mem = cfg.memory_budget.unwrap_or(2000);
                let b_user = cfg.user_budget.unwrap_or(1500);
                for (id, m, st) in store.memories_all()? {
                    let tag = if st == "user" { "user" } else { "memory" };
                    println!("[{id}] ({tag}) {m}");
                }
                println!(
                    "用量: memory {}/{} · user {}/{}",
                    memory::used(&store, "memory")?,
                    b_mem,
                    memory::used(&store, "user")?,
                    b_user
                );
            }
        }
        Cmd::Remember { text, store: which } => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            let which = memory::norm_store(&which).map_err(|e| anyhow::anyhow!(e))?;
            memory::add(&store, which, &text)?;
            println!("已记住[{which}]");
        }
        Cmd::Balance => {
            let cfg = config::Config::load()?;
            let url = format!("{}/user/balance", cfg.model.api_base.trim_end_matches('/').trim_end_matches("/v1"));
            let v: serde_json::Value = reqwest::Client::new()
                .get(&url)
                .bearer_auth(&cfg.model.api_key)
                .send()
                .await?
                .json()
                .await?;
            println!("{v}");
        }
        Cmd::Export { session, json, out } => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            let rows = store.all_messages(&session)?;
            if rows.is_empty() {
                let mut hint = String::new();
                if let Ok(ss) = store.session_list() {
                    let keys: Vec<String> = ss.iter().take(6).map(|r| r.0.clone()).collect();
                    if !keys.is_empty() {
                        hint = format!("（本地已知会话: {}）", keys.join(" , "));
                    }
                }
                anyhow::bail!("会话 {session} 没有消息{hint}");
            }
            let text = if json {
                let arr: Vec<serde_json::Value> = rows
                    .iter()
                    .map(|(id, role, content, ts)| {
                        serde_json::json!({"id": id, "role": role, "content": content, "ts": ts})
                    })
                    .collect();
                serde_json::to_string_pretty(&arr)?
            } else {
                let mut s = format!("# lyzbot 会话导出: {session}\n（共 {} 条消息）\n", rows.len());
                for (_id, role, content, ts) in &rows {
                    let r = match role.as_str() {
                        "user" => "用户",
                        "assistant" => "助手",
                        o => o,
                    };
                    s.push_str(&format!("\n## {r}（ts {ts}）\n\n{content}\n"));
                }
                s
            };
            match out {
                Some(p) => {
                    std::fs::write(&p, &text)?;
                    println!("已导出 {} 条消息 → {}", rows.len(), p);
                }
                None => println!("{text}"),
            }
        }
        Cmd::Checkpoint { sub } => match sub {
            CheckpointCmd::List => println!("{}", checkpoint::list_text()),
            CheckpointCmd::Restore { ts } => println!("{}", checkpoint::restore_ts(&ts)?),
        },
        Cmd::Snapshot { sub } => match sub {
            SnapshotCmd::List => println!("{}", snapshot::list_text()),
            SnapshotCmd::Restore { ts } => match ts {
                Some(t) => println!("{}", snapshot::restore_ts(&t)?),
                None => match snapshot::restore_latest()? {
                    Some(msg) => println!("{msg}"),
                    None => println!("没有可恢复的快照"),
                },
            },
        },
        Cmd::Models => {
            let cfg = config::Config::load()?;
            let url = format!("{}/models", cfg.model.api_base.trim_end_matches('/'));
            let v: serde_json::Value = reqwest::Client::new()
                .get(&url)
                .bearer_auth(&cfg.model.api_key)
                .send()
                .await?
                .json()
                .await?;
            if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
                for m in arr {
                    println!("{}", m.get("id").and_then(|x| x.as_str()).unwrap_or("?"));
                }
            } else {
                println!("{v}");
            }
        }
        Cmd::Usage => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            let rows = store.usage_rows()?;
            if rows.is_empty() {
                println!("（还没有用量记录——从本次升级后开始累积）");
            }
            let (mut tp, mut tc) = (0i64, 0i64);
            for (day, sess, p, c) in rows {
                println!("{day} | {sess} | prompt={p} completion={c} total={}", p + c);
                tp += p;
                tc += c;
            }
            if tp + tc > 0 {
                println!("合计: prompt={tp} completion={tc} total={}", tp + tc);
            }
        }
        Cmd::Sessions => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            let rows = store.session_list()?;
            if rows.is_empty() {
                println!("（无会话）");
            }
            for (sess, n, last) in rows {
                println!("{sess} | {n} 条 | 最后活动 {last}");
            }
        }
        Cmd::Optimize => {
            let cfg = config::Config::load()?;
            let dbp = cfg.db_path();
            if !dbp.exists() {
                anyhow::bail!("数据库不存在: {}", dbp.display());
            }
            let before = std::fs::metadata(&dbp).map(|m| m.len()).unwrap_or(0);
            println!("数据库: {}（{:.1} MB）", dbp.display(), before as f64 / 1e6);
            let st = store::Store::open(&dbp)?;
            let ic = st.integrity_check()?;
            if ic == "ok" {
                println!("✅ integrity_check: ok");
            } else {
                println!("⚠️ integrity_check 非 ok: {ic}");
            }
            match st.vacuum() {
                Ok(_) => {
                    let after = std::fs::metadata(&dbp).map(|m| m.len()).unwrap_or(0);
                    println!(
                        "✅ VACUUM 完成: {:.1} MB → {:.1} MB（回收 {:.1} MB）",
                        before as f64 / 1e6,
                        after as f64 / 1e6,
                        before.saturating_sub(after) as f64 / 1e6
                    );
                }
                Err(e) => {
                    println!("❌ VACUUM 失败: {e}");
                    println!("（VACUUM 需要独占；服务在跑时先停：systemctl --user stop lyzbot lyzbot-wecom lyzbot-weixin，跑完再 start）");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Profile { sub } => {
            let base = config::home_dir_default();
            let lb = profile::local_bin_dir();
            let lines = match sub {
                ProfileCmd::List => profile::list_lines(&base),
                ProfileCmd::Show { name } => profile::show_lines(&base, &name)?,
                ProfileCmd::Create {
                    name,
                    clone,
                    clone_all,
                    clone_from,
                    clone_channels,
                    no_credentials,
                    no_alias,
                    description,
                } => {
                    let opts = profile::CreateOpts {
                        clone,
                        clone_all,
                        clone_from,
                        clone_channels,
                        no_credentials,
                        no_alias,
                        description,
                    };
                    profile::create(&base, &name, &opts, Some(&lb))?
                }
                ProfileCmd::Describe { name, text } => profile::describe(&base, &name, &text)?,
                ProfileCmd::Alias { sub } => match sub {
                    AliasCmd::List => profile::alias_list(&lb),
                    AliasCmd::Add { alias, profile } => profile::alias_add(&base, &lb, &alias, &profile)?,
                    AliasCmd::Remove { alias } => profile::alias_remove(&lb, &alias)?,
                },
                ProfileCmd::Use { name } => profile::use_profile(&base, &name)?,
                ProfileCmd::Rename { old, new } => profile::rename(&base, &old, &new, Some(&lb))?,
                ProfileCmd::Delete { name, yes } => profile::delete(&base, &name, yes, Some(&lb))?,
                ProfileCmd::Export { name, out } => profile::export(&base, &name, out.as_deref())?,
                ProfileCmd::Import { archive, name } => {
                    profile::import_profile(&base, &archive, name.as_deref(), Some(&lb))?
                }
            };
            for l in lines {
                println!("{l}");
            }
        }
        Cmd::Curator { args } => {
            let cfg = config::Config::load()?;
            let dir = cfg.skills_dir();
            let pol = skills::CuratorPolicy::from_cfg(cfg.curator.as_ref());
            let sub = args.first().map(|s| s.as_str()).unwrap_or("status");
            let need = |i: usize| -> Result<String, anyhow::Error> {
                args.get(i)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("用法: lyzbot curator {sub} <技能名>"))
            };
            match sub {
                "status" => println!("{}", skills::curator_status_text(&dir, &pol)),
                "run" => {
                    let apply = args.iter().any(|a| a == "--apply");
                    let rep = skills::curator_run(&dir, &pol, skills::now_unix(), apply, "user").map_err(|e| anyhow::anyhow!(e))?;
                    println!("{}", skills::curator_report_text(&rep));
                }
                "archive" => {
                    let n = need(1)?;
                    println!("{}", skills::archive(&dir, &n).map_err(|e| anyhow::anyhow!(e))?);
                    skills::append_ledger(&dir, "user", "archive", &n, "手动归档");
                }
                "restore" => {
                    let n = need(1)?;
                    println!("{}", skills::restore(&dir, &n).map_err(|e| anyhow::anyhow!(e))?);
                    skills::append_ledger(&dir, "user", "restore", &n, "手动恢复");
                }
                "pin" | "unpin" => {
                    let n = need(1)?;
                    let p = sub == "pin";
                    skills::set_pinned(&dir, &n, p);
                    skills::append_ledger(&dir, "user", if p { "pin" } else { "unpin" }, &n, "");
                    println!("{} {}", n, if p { "已 pin（豁免 curator 自动转换）" } else { "已 unpin" });
                }
                "lock" | "unlock" => {
                    let n = need(1)?;
                    let l = sub == "lock";
                    if skills::load(&dir, &n).is_none() {
                        println!("没有这个技能: {n}");
                    } else {
                        skills::set_locked(&dir, &n, l);
                        skills::append_ledger(&dir, "user", if l { "lock" } else { "unlock" }, &n, "");
                        println!(
                            "{} {}",
                            n,
                            if l {
                                "已锁定（agent 的 skill_manage 改不动它；curator 自动巡检豁免；仍可读/自动加载）"
                            } else {
                                "已解锁"
                            }
                        );
                    }
                }
                "adopt" => {
                    let arg = need(1)?;
                    if arg == "--all" {
                        let names: Vec<String> = skills::index(&dir)
                            .into_iter()
                            .map(|s| s.name)
                            .filter(|n| skills::locate(&dir, n).is_some())
                            .collect();
                        for n in &names {
                            skills::curator_adopt(&dir, n);
                        }
                        skills::append_ledger(&dir, "user", "adopt", "--all", &format!("{} 个", names.len()));
                        println!("已纳管 {} 个技能（curator 以后会对长期闲置的执行自动归档）", names.len());
                    } else {
                        skills::curator_adopt(&dir, &arg);
                        skills::append_ledger(&dir, "user", "adopt", &arg, "");
                        println!("已纳管 {arg}");
                    }
                }
                "ledger" => {
                    for l in skills::read_ledger_tail(&dir, 30) {
                        println!("{l}");
                    }
                }
                "backup" => {
                    let p = skills::backup(&dir, skills::now_unix()).map_err(|e| anyhow::anyhow!(e))?;
                    println!("已备份 skills 目录 → {}", p.display());
                }
                "rollback" => {
                    let ts = need(1)?;
                    println!("{}", skills::rollback(&dir, &ts).map_err(|e| anyhow::anyhow!(e))?);
                }
                _ => println!(
                    "用法: lyzbot curator status | run [--apply] | archive <名> | restore <名> | pin <名> | unpin <名> | lock <名> | unlock <名> | adopt <名|--all> | ledger | backup | rollback <备份时间戳>"
                ),
            }
        }
        Cmd::Doctor => {
            let mut problems = 0u32;
            let dir = config::data_dir();
            let prof = if config::profile().is_empty() { "default".to_string() } else { config::profile() };
            println!("数据目录: {}（profile={prof}）", dir.display());
            if !dir.exists() {
                problems += 1;
                println!("❌ 数据目录不存在（先跑 lyzbot init，或检查 --profile）");
            }
            match config::Config::load() {
                Ok(cfg) => {
                    println!(
                        "✅ 配置可读: {}（api_base={} model={}）",
                        config::Config::path().display(),
                        cfg.model.api_base,
                        cfg.model.model
                    );
                    let dbp = cfg.db_path();
                    if dbp.exists() {
                        match store::Store::open(&dbp) {
                            Ok(st) => {
                                let sz = std::fs::metadata(&dbp).map(|m| m.len()).unwrap_or(0);
                                match st.integrity_check() {
                                    Ok(v) if v == "ok" => println!(
                                        "✅ 数据库完整性 ok（{:.1} MB） {}",
                                        sz as f64 / 1e6,
                                        dbp.display()
                                    ),
                                    Ok(v) => {
                                        problems += 1;
                                        println!("❌ 数据库完整性异常: {v}");
                                    }
                                    Err(e) => {
                                        problems += 1;
                                        println!("❌ integrity_check 失败: {e}");
                                    }
                                }
                                match st.user_version() {
                                    Ok(v) if v == store::SCHEMA_VERSION => {
                                        println!("✅ schema 版本 {v}（最新）")
                                    }
                                    Ok(v) if v < store::SCHEMA_VERSION => println!(
                                        "⚠️ schema 版本 {v} < 期望 {}（本次打开已自动迁移并盖章）",
                                        store::SCHEMA_VERSION
                                    ),
                                    Ok(v) => {
                                        problems += 1;
                                        println!(
                                            "❌ schema 版本 {v} > 本程序支持的 {}（程序旧了，请升级 lyzbot）",
                                            store::SCHEMA_VERSION
                                        );
                                    }
                                    Err(e) => println!("⚠️ 读 user_version 失败: {e}"),
                                }
                                if let Ok((pc, ps, fl)) = st.page_stats() {
                                    let free_mb = (fl as f64) * (ps as f64) / 1e6;
                                    let total_mb = (pc as f64) * (ps as f64) / 1e6;
                                    if total_mb > 10.0 && free_mb > total_mb * 0.25 {
                                        println!(
                                            "⚠️ 空闲页 {free_mb:.1} MB / {total_mb:.1} MB（>25%）——可跑 `lyzbot optimize` 回收"
                                        );
                                    }
                                }
                                if let Ok(ss) = st.session_list() {
                                    println!("ℹ️ 会话 {} 个", ss.len());
                                }
                                if let Ok(rows) = st.sub_rows_prefix("") {
                                    if !rows.is_empty() {
                                        println!("ℹ️ 持久化子代理 {} 条（重启恢复用）", rows.len());
                                    }
                                }
                                if let Ok(bg) = st.bg_list_prefix("") {
                                    if !bg.is_empty() {
                                        println!("ℹ️ 未完成后台任务 {} 个", bg.len());
                                    }
                                }
                            }
                            Err(e) => {
                                problems += 1;
                                println!("❌ 打开数据库失败: {e}");
                            }
                        }
                    } else {
                        println!("ℹ️ 数据库还没创建（首次运行后生成）");
                    }
                    // 工具 JSON
                    let tdir = cfg.tools_dir();
                    let (mut ok_n, mut bad) = (0u32, Vec::new());
                    if let Ok(rd) = std::fs::read_dir(&tdir) {
                        for e in rd.flatten() {
                            let p = e.path();
                            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                                let valid = std::fs::read_to_string(&p)
                                    .ok()
                                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                                    .map(|v| {
                                        v["name"].as_str().map(|s| !s.is_empty()).unwrap_or(false)
                                            && v["command"].is_array()
                                    })
                                    .unwrap_or(false);
                                if valid {
                                    ok_n += 1;
                                } else {
                                    bad.push(
                                        p.file_name().unwrap_or_default().to_string_lossy().to_string(),
                                    );
                                }
                            }
                        }
                    }
                    if bad.is_empty() {
                        println!("✅ 工具 JSON {ok_n} 个全部合法（{}）", tdir.display());
                    } else {
                        problems += 1;
                        println!("❌ 工具 JSON {ok_n} 合法，{} 个非法: {}", bad.len(), bad.join(", "));
                    }
                    // 沙箱档 + execpolicy 规则
                    match sandbox::SandboxMode::parse(cfg.sandbox.as_deref().unwrap_or("")) {
                        Some(m) => println!("✅ 沙箱档: {}（{}）", m.as_str(), m.hint_cn()),
                        None => {
                            problems += 1;
                            println!(
                                "❌ sandbox = {:?} 无效（应为 read-only / workspace-write / danger-full-access）",
                                cfg.sandbox
                            );
                        }
                    }
                    let ep = execpolicy::rules_path();
                    match std::fs::read_to_string(&ep) {
                        Ok(text) => {
                            let rules = execpolicy::parse_rules(&text);
                            let probs = execpolicy::lint(&text);
                            if probs.is_empty() {
                                println!("✅ execpolicy: {} 条规则（{}）", rules.len(), ep.display());
                            } else {
                                problems += 1;
                                println!(
                                    "❌ execpolicy 有 {} 行有问题（{}）:",
                                    probs.len(),
                                    ep.display()
                                );
                                for l in probs {
                                    println!("   {l}");
                                }
                            }
                        }
                        Err(_) => println!(
                            "ℹ️ execpolicy: 未配置（{} 不存在，不表态）",
                            ep.display()
                        ),
                    }
                    // 技能 / 插件 / 钩子
                    let nskills = skills::index(&cfg.skills_dir()).len();
                    println!("ℹ️ 技能 {nskills} 个（{}）", cfg.skills_dir().display());
                    let pl = plugins::scan(&dir);
                    let npl = pl.iter().filter(|(_, _, en)| *en).count();
                    println!("ℹ️ 插件包 {} 个（启用 {npl}）", pl.len());
                    let hooks_dir = dir.join("hooks");
                    if let Ok(rd) = std::fs::read_dir(&hooks_dir) {
                        let mut parts: Vec<String> = Vec::new();
                        for e in rd.flatten().filter(|e| e.path().is_dir()) {
                            let n = std::fs::read_dir(e.path()).map(|r| r.flatten().count()).unwrap_or(0);
                            if n > 0 {
                                parts.push(format!("{}:{n}", e.file_name().to_string_lossy()));
                            }
                        }
                        if !parts.is_empty() {
                            parts.sort();
                            println!("ℹ️ 钩子 {}", parts.join(" "));
                        }
                    }
                }
                Err(e) => {
                    problems += 1;
                    println!("❌ 配置加载失败: {e}");
                }
            }
            doctor_macos();
            doctor_linux();
            if problems == 0 {
                println!("✅ 体检完成：没有发现问题");
            } else {
                println!("❌ 体检完成：{problems} 个问题（见上）");
                std::process::exit(1);
            }
        }
        Cmd::Chat { prompt } => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            let reg = tools::ToolRegistry::discover(&cfg.tools_dir())?;
            let outbox = std::sync::Mutex::new(Vec::new());
            let bg_jobs = std::sync::Mutex::new(Vec::new());
            let agent = agents::Agent { cfg: &cfg, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: false, observer: None, approve: None };
            let out = if let Some(q) = exec::parse_btw(&prompt) {
                if q.is_empty() {
                    exec::BTW_HELP.to_string()
                } else {
                    agents::side_question(&cfg, &store, "local", &q).await?
                }
            } else {
                let expanded = crate::skills::expand_slash_skill(&cfg.skills_dir(), prompt.clone());
                if expanded != prompt {
                    agent.run("local", &expanded).await?
                } else if let Some(reply) = exec::session_command(&prompt, &store, &cfg, "local") {
                    reply
                } else {
                    agent.run("local", &prompt).await?
                }
            };
            println!("{out}");
            for p in outbox.into_inner().unwrap() {
                println!("MEDIA:{p}");
            }
        }
        Cmd::Cron { sub } => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            match sub {
                CronCmd::List => {
                    let rows = store.cron_list()?;
                    if rows.is_empty() {
                        println!("（无定时任务）");
                    }
                    for r in rows {
                        println!(
                            "[{}] {} | {} | {} | target={}{} | last_run={}",
                            r.id,
                            if r.enabled { "启用" } else { "停用" },
                            r.cron,
                            r.prompt,
                            r.target,
                            if r.selfheal { " | 自愈" } else { "" },
                            if r.last_run > 0 {
                                cron::format_minute_local(r.last_run)
                            } else {
                                "从未运行".to_string()
                            }
                        );
                        if !r.script.is_empty() {
                            println!("    script={}", r.script);
                        }
                    }
                }
                CronCmd::Add { expr, prompt, target, script, selfheal } => {
                    if expr.split_whitespace().count() != 5 {
                        anyhow::bail!(
                            "cron 表达式要 5 个字段：分 时 日 月 周（例：\"30 9 * * *\" 每天 9:30）"
                        );
                    }
                    if !(target.starts_with("qq:") || target.starts_with("wecom:") || target.starts_with("weixin:") || target == "local") {
                        anyhow::bail!(
                            "target 要以 qq: / wecom: / weixin: 开头（qq:c2c:<openid> / qq:group:<gid> / wecom:single:<userid> / wecom:group:<chatid> / weixin:<userid>），或 \"local\"（不推送，结果写 <data_dir>/cron/output/<id>.md）"
                        );
                    }
                    if prompt.trim().is_empty() && script.trim().is_empty() {
                        anyhow::bail!("prompt 与 --script 至少给一个");
                    }
                    let id = store.cron_add_ex(&expr, &prompt, &target, &script, selfheal)?;
                    println!(
                        "已添加定时任务 [{id}] {expr} → {target}{}",
                        if selfheal { "（自愈模式）" } else { "" }
                    );
                    println!("（对应通道进程在跑即生效：QQ=lyzbot.service，企微=lyzbot-wecom，微信=lyzbot-weixin）");
                }
                CronCmd::Rm { id } => {
                    println!("{}", if store.cron_remove(id)? { "已删除" } else { "未找到该任务" });
                }
                CronCmd::Enable { id } => {
                    println!("{}", if store.cron_set_enabled(id, true)? { "已启用" } else { "未找到该任务" });
                }
                CronCmd::Disable { id } => {
                    println!("{}", if store.cron_set_enabled(id, false)? { "已停用" } else { "未找到该任务" });
                }
                CronCmd::Run { id } => {
                    let row = store.cron_list()?.into_iter().find(|r| r.id == id);
                    match row {
                        Some(r) => {
                            let cfg2 = Arc::new(config::Config::load()?);
                            let (text, media) =
                                exec_cron_job(&cfg2, &r, cron::minute_key()).await;
                            println!("{text}");
                            for m in media {
                                println!("MEDIA: {m}");
                            }
                        }
                        None => println!("未找到该任务"),
                    }
                }
            }
        }
        Cmd::Approve { sub } => {
            let cfg = config::Config::load()?;
            let store = store::Store::open(&cfg.db_path())?;
            match sub {
                ApproveCmd::List => {
                    let tools = store.approve_allow_list()?;
                    let rules = store.approve_rule_list()?;
                    if tools.is_empty() && rules.is_empty() {
                        println!("（白名单为空）");
                    }
                    for t in tools {
                        println!("工具\t{t}");
                    }
                    for (k, reason, _ts) in rules {
                        println!("规则\t{k}\t（{reason}）");
                    }
                }
                ApproveCmd::Rm { tool } => {
                    println!("{}", if store.approve_allow_remove(&tool)? { "已移除（下次会重新弹审批）" } else { "白名单里没有该工具" });
                }
                ApproveCmd::RuleRm { key } => {
                    let hits: Vec<String> = store
                        .approve_rule_list()?
                        .into_iter()
                        .map(|(k, _, _)| k)
                        .filter(|k| k == &key || k.contains(&key))
                        .collect();
                    if hits.is_empty() {
                        println!("规则白名单里没有匹配「{key}」的条目（lyzbot approve list 看全部）");
                    }
                    for k in hits {
                        println!("{} {k}", if store.approve_rule_remove(&k)? { "已移除" } else { "未找到" });
                    }
                }
            }
        }
        Cmd::Dashboard { bind, allow_write, all, nodes, insecure_plain_http, cluster_share_content, link_listen, link_to, link_name, link_token, link_pin } => {
            dashboard::run(
                &bind,
                allow_write,
                all,
                if nodes.is_empty() { None } else { Some(nodes.as_str()) },
                true,
                insecure_plain_http,
                cluster_share_content,
                dashboard::LinkOpts {
                    listen: if link_listen.is_empty() { None } else { Some(link_listen) },
                    to: if link_to.is_empty() { None } else { Some(link_to) },
                    name: link_name,
                    token: if link_token.is_empty() { None } else { Some(link_token) },
                    pin: if link_pin.is_empty() { None } else { Some(link_pin) },
                },
            )
            .await?;
        }
        Cmd::Serve { bind, all, nodes, insecure_plain_http, cluster_share_content, link_listen, link_to, link_name, link_token, link_pin } => {
            update::mark_started(&config::home_dir_default());
            lessons::ensure_draft_timer_quiet();
            incidents::spawn_hang_watchdog("serve");
            dashboard::run(
                &bind,
                false,
                all,
                if nodes.is_empty() { None } else { Some(nodes.as_str()) },
                false,
                insecure_plain_http,
                cluster_share_content,
                dashboard::LinkOpts {
                    listen: if link_listen.is_empty() { None } else { Some(link_listen) },
                    to: if link_to.is_empty() { None } else { Some(link_to) },
                    name: link_name,
                    token: if link_token.is_empty() { None } else { Some(link_token) },
                    pin: if link_pin.is_empty() { None } else { Some(link_pin) },
                },
            )
            .await?;
        }
        Cmd::Pause { reason } => {
            let p = config::pause(&reason)?;
            println!("⏸ 已暂停（标记 {}）；新消息与 cron 都不执行。恢复: lyzbot resume", p.display());
        }
        Cmd::Resume => {
            let was = config::resume()?;
            if was {
                println!("▶️ 已恢复（PAUSED 标记已删除）");
            } else {
                println!("（当前未处于暂停状态）");
            }
        }
        Cmd::Update { check, yes, version, rollback } => {
            let code = update::cli_update(check, yes, version.as_deref(), rollback).await?;
            if code != 0 {
                std::process::exit(code);
            }
        }
        Cmd::Status => {
            let prof = if config::profile().is_empty() { "default".to_string() } else { config::profile() };
            let dir = config::data_dir();
            println!("profile: {prof}  数据目录: {}", dir.display());
            println!(
                "暂停: {}",
                if config::is_paused() {
                    "⏸ 是（<data_dir>/PAUSED；lyzbot resume 恢复）"
                } else {
                    "▶️ 否"
                }
            );
            let cfg = config::Config::load();
            match &cfg {
                Ok(c) => {
                    println!(
                        "配置: ✅ {}  model={}  api_base={}",
                        config::Config::path().display(),
                        c.model.model,
                        c.model.api_base
                    );
                    let mut ch: Vec<&str> = Vec::new();
                    if c.qq.is_some() {
                        ch.push("qq");
                    }
                    if c.wecom.is_some() {
                        ch.push("wecom");
                    }
                    if c.weixin.is_some() {
                        ch.push("weixin");
                    }
                    // 个人微信 ClawBot 的登录凭据在 <data_dir>/weixin_session.json，不在 config.toml 里
                    if !ch.contains(&"weixin") && dir.join("weixin_session.json").exists() {
                        ch.push("weixin（登录凭据）");
                    }
                    println!("通道: {}", if ch.is_empty() { "（未配置任何通道）".to_string() } else { ch.join(" ") });
                    let sb = sandbox::SandboxMode::parse(c.sandbox.as_deref().unwrap_or(""))
                        .unwrap_or(sandbox::SandboxMode::WorkspaceWrite);
                    let epn = std::fs::read_to_string(execpolicy::rules_path())
                        .map(|t| execpolicy::parse_rules(&t).len())
                        .unwrap_or(0);
                    println!("沙箱: {}  execpolicy: {} 条规则", sb.as_str(), epn);
                    {
                        let eff = crate::model::resolve_model_cfg(&c.model);
                        let tier = crate::agents::resolve_tier(&eff).await;
                        let why = if c.model.tier.is_some() {
                            "config 指定"
                        } else if crate::model::is_local_base(&eff.api_base) {
                            "本机端点"
                        } else if let Some(cw) = crate::model::probe_cached(&eff).await.context_window {
                            if cw < crate::agents::WEAK_CONTEXT_WINDOW { "探测窗口<32k" } else { "探测窗口≥32k" }
                        } else {
                            "默认"
                        };
                        println!("模型档位: {tier}（{why}）");
                        // 上下文预算（统一口径见 src/ctxplan.rs）与自适应状态
                        let cw = if c.context_window.is_some() {
                            c.context_window
                        } else {
                            crate::model::probe_cached(&eff).await.context_window
                        };
                        let auto_on = c.context_auto.unwrap_or(true);
                        let auto = if auto_on {
                            crate::ctxplan::load(&crate::ctxplan::default_path())
                        } else {
                            crate::ctxplan::Auto::default()
                        };
                        let p = crate::ctxplan::plan(
                            c.context_tokens,
                            c.context_budget,
                            cw,
                            c.context_cap_tokens,
                            tier == "weak",
                            if auto_on { auto.mult } else { 1.0 },
                        );
                        let auto_txt = if !auto_on {
                            "关闭".to_string()
                        } else if (auto.mult - 1.0).abs() < 1e-9 {
                            "×1.00（默认）".to_string()
                        } else if auto.reason.is_empty() {
                            format!("×{:.2}", auto.mult)
                        } else {
                            format!("×{:.2}（{}）", auto.mult, auto.reason)
                        };
                        println!(
                            "上下文预算: {} tokens（{}；soft {} / hard {}；auto {}）",
                            p.budget_tokens, p.source, p.soft_tokens, p.hard_tokens, auto_txt
                        );
                    }
                }
                Err(e) => println!("配置: ❌ {e:#}"),
            }
            if let Ok(c) = &cfg {
                if let Ok(st) = store::Store::open(&c.db_path()) {
                    let sess = st.session_list().map(|v| v.len()).unwrap_or(0);
                    let crons = st.cron_list().unwrap_or_default();
                    let enabled = crons.iter().filter(|r| r.enabled).count();
                    println!("会话: {sess}  cron: {} 条（启用 {enabled}）", crons.len());
                }
            }
            let tools_dir = match &cfg {
                Ok(c) => c.tools_dir(),
                Err(_) => dir.join("tools"),
            };
            match tools::ToolRegistry::discover(&tools_dir) {
                Ok(reg) => println!("工具: {} 个", reg.defs.len()),
                Err(e) => println!("工具: ❌ {e:#}"),
            }
            println!("技能: {} 个", skills::index(&dir.join("skills")).len());
            let agents = service::installed_agents();
            if agents.is_empty() {
                println!("常驻服务: 未安装（lyzbot service install --channel qq）");
            } else {
                for (label, _p, running, st) in agents {
                    println!("常驻服务: {} {label} ({st})", if running { "✅ running" } else { "⚠️ 未运行" });
                }
            }
        }
        Cmd::Totp { sub } => {
            let dir = config::data_dir();
            match sub {
                TotpCmd::Init { force } => {
                    let existed = totp::secret_path(&dir).exists() || totp::armed_fingerprint(&dir).is_some();
                    if existed && !force {
                        anyhow::bail!(
                            "已有虚拟 MFA 密钥（{}）；重设会让旧验证器里的码全部失效并改变密钥指纹。确认重设请加 --force",
                            totp::secret_path(&dir).display()
                        );
                    }
                    let secret = totp::init_secret(&dir)?;
                    let fp = totp::secret_fingerprint(&secret);
                    if existed {
                        crate::audit::log_to(&dir, "dashboard", "dashboard", serde_json::json!({"op": "totp_reset", "fp": fp}));
                        println!("⚠️ 已重设（覆盖旧密钥，验证器需重新录入；已记审计 totp_reset）");
                    } else {
                        crate::audit::log_to(&dir, "dashboard", "dashboard", serde_json::json!({"op": "totp_init", "fp": fp}));
                    }
                    println!("✅ 已生成虚拟 MFA（TOTP）密钥: {}（AES-256-GCM 加密保存 0400，key: {} 0600）", totp::secret_path(&dir).display(), totp::key_path(&dir).display());
                    println!("密钥（base32，手动录入验证器）: {secret}");
                    println!("otpauth URI: {}", totp::otpauth_uri(&secret, &link::local_hostname()));
                    println!("（验证器设置：基于时间 / 6 位 / 30 秒 / SHA1）");
                    println!("启用后：进入 dashboard 页面、开新远程会话（写操作若开启）都要 6 位验证码。");
                    println!("密钥指纹（{fp}）已记入 dashboard_totp.armed：之后 secret 被删/被换会按 fail-closed 拒绝并审计（mfa_secret_missing / mfa_secret_mismatch），不会静默关闭 MFA。");
                }
                TotpCmd::Encrypt => {
                    match totp::encrypt_secret_in_place(&dir) {
                        Ok(true) => println!("✅ 已把明文 secret 加密保存（AES-256-GCM；key: {}）", totp::key_path(&dir).display()),
                        Ok(false) => println!("无需加密：secret 不存在或已是加密格式（{}）", totp::secret_path(&dir).display()),
                        Err(e) => anyhow::bail!("加密失败: {e}"),
                    }
                }
                TotpCmd::Verify { code } => {
                    let Some(secret) = totp::load_secret(&dir) else {
                        anyhow::bail!("未配置虚拟 MFA（先跑 `lyzbot totp init`）");
                    };
                    // 旧明文 secret 顺手迁成加密存储（幂等）
                    let _ = totp::encrypt_secret_in_place(&dir);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    match totp::verify_step(&dir, &secret, &code, now) {
                        Some(_) => println!("✅ 验证码正确（已记入已用，同一码 30s 内不可重复）"),
                        None => {
                            println!("❌ 验证码错误或已用过");
                            std::process::exit(1);
                        }
                    }
                }
            }
        }
        Cmd::Token { sub } => match sub {
            TokenCmd::Rotate => {
                let dir = config::data_dir();
                let t = dashboard::rotate_token(&dir).map_err(|e| anyhow::anyhow!(e))?;
                println!("✅ 已轮换 dashboard token: {}", dir.join("dashboard_token").display());
                println!("新 token: {t}");
                println!("（重启 dashboard 后生效：旧 token / 旧 cookie 全部失效；访问 /?t=<新 token>）");
            }
        },
        Cmd::Service { sub } => match sub {
            ServiceCmd::Install { channel, profile, name } => service::install(&channel, &profile, name.as_deref())?,
            ServiceCmd::Uninstall { name } => service::uninstall(&name)?,
            ServiceCmd::Status { name } => service::status(name.as_deref())?,
            ServiceCmd::Logs { name, lines } => service::logs(&name, lines)?,
        },
        Cmd::Supervise { sub } => match sub.unwrap_or(SuperviseCmd::Run) {
            SuperviseCmd::Run => supervise::cli_run().await?,
            SuperviseCmd::Start => supervise::cli_start().await?,
            SuperviseCmd::Stop => supervise::cli_stop().await?,
            SuperviseCmd::Restart => supervise::cli_restart().await?,
            SuperviseCmd::Status => supervise::cli_status()?,
        },
        Cmd::Incidents { days, json } => {
            let base = config::home_dir_default();
            if json {
                println!("{}", serde_json::to_string_pretty(&incidents::summary_json(&base, days, 500))?);
            } else {
                print!("{}", incidents::report_text(&base, days));
            }
        }
        Cmd::Lessons { days, json, draft, force, install_timer } => {
            let base = config::data_dir();
            if install_timer {
                match lessons::install_draft_timer() {
                    Ok(m) => println!("✅ {m}"),
                    Err(e) => {
                        eprintln!("❌ 安装定时任务失败: {e}");
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }
            if draft {
                let cfg = config::Config::load()?;
                let rep = lessons::run_draft(&base, &cfg, days, force).await.map_err(|e| anyhow::anyhow!(e))?;
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "incidents": rep.incidents,
                            "failures": rep.failures,
                            "drafted": rep.drafts,
                            "skipped": rep.skipped,
                            "raw_empty": rep.raw_empty,
                        }))?
                    );
                } else if rep.incidents == 0 && rep.failures == 0 {
                    println!("最近 {days} 天没有 incidents 或失败工具调用，无需生成草稿。");
                } else if rep.drafts.is_empty() && rep.skipped.is_empty() {
                    println!(
                        "素材：incidents {} 组 / 失败调用 {} 组 → 模型认为无可沉淀的坑（或全被跳过）。",
                        rep.incidents, rep.failures
                    );
                } else {
                    println!("素材：incidents {} 组 / 失败调用 {} 组", rep.incidents, rep.failures);
                    for l in &rep.drafts {
                        println!("✅ 写入草稿 [{}] {} (id={})", l.status, l.title, l.id);
                    }
                    for s in &rep.skipped {
                        println!("↷ {s}");
                    }
                }
            } else if json {
                println!("{}", serde_json::to_string_pretty(&lessons::summary_json(&base, days, 500))?);
            } else {
                print!("{}", lessons::report_text(&base, days));
            }
        }
        Cmd::Qq { sub } => {
            if let Some(QqCmd::Bind) = sub {
                return qqbind::bind().await;
            }
            update::mark_started(&config::home_dir_default());
            lessons::ensure_draft_timer_quiet();
            incidents::spawn_hang_watchdog("qq");
            let cfg = Arc::new(config::Config::load()?);
            let qq_cfg = cfg
                .qq
                .clone()
                .ok_or_else(|| anyhow::anyhow!("config 里缺少 [qq] 段"))?;
            let client = Arc::new(channel::qq::QqClient::new(qq_cfg));
            // 上次 /restart 重启回来 → 发确认（轮询等通道/网络就绪，最多 ~60s）
            if let Some(t) = take_restart_notify("qq:") {
                if let Some(target) = channel::qq::Target::parse(&t) {
                    let c = client.clone();
                    tokio::spawn(async move {
                        for _ in 0..30 {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            if c.send(&target, "", "✅ lyzbot 已重启，服务恢复正常。").await.is_ok() {
                                tracing::info!("重启确认已发送 → {t}");
                                break;
                            }
                        }
                    });
                }
            }
            let (tx, mut rx) = tokio::sync::mpsc::channel::<channel::qq::Inbound>(64);

            // 审批：本进程内各会话的待确认答复通道（session → oneshot）
            let pending: approve::Pending = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
            let exec_rx = exec::SessionExec::new();
            respawn_bg_watchers_qq(&cfg, &client, &exec_rx);
            respawn_subagents_qq(&cfg, &client, &exec_rx);

            // /goal 自动续跑驱动（学 dsh goal-round-driver）：armed+active 且该会话空闲 → 起一轮
            {
                let cfg_g = cfg.clone();
                let c_g = client.clone();
                let exec_g = exec_rx.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_GOAL_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(20u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        for sess in crate::goals::armed_sessions() {
                            if !sess.starts_with("qq:") {
                                continue;
                            }
                            let slock = exec_g.lock_for(&sess);
                            let Ok(_g) = slock.try_lock() else { continue };
                            if let Some(reply) = goal_round_turn(&cfg_g, &sess).await {
                                if let Some(t) = channel::qq::Target::parse(&sess) {
                                    if let Err(e) = c_g.send(&t, "", &reply).await {
                                        tracing::warn!(%sess, "goal 续跑回复发送失败: {e}");
                                    }
                                }
                            }
                        }
                    }
                });
            }
            // 技能复盘提醒：后台复盘真改了技能 → 发一条短消息告诉用户（review::take_notices）
            {
                let c_n = client.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_NOTICE_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(5u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        for (sess, text) in crate::review::take_notices("qq:") {
                            if let Some(t) = channel::qq::Target::parse(&sess) {
                                if let Err(e) = c_n.send(&t, "", &text).await {
                                    tracing::warn!(%sess, "技能复盘提醒发送失败: {e}");
                                }
                            }
                        }
                    }
                });
            }
            // /update 版本检查 ticker：间隔到了查 GitHub；有新版通知最近会话（auto_apply 则装完重启）
            let last_target_u: Arc<std::sync::Mutex<Option<channel::qq::Target>>> =
                Arc::new(std::sync::Mutex::new(None));
            {
                let cfg_u = cfg.clone();
                let c_u = client.clone();
                let t_u = last_target_u.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_UPDATE_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(600u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        let (text, restart) = match update::tick(&cfg_u, &config::home_dir_default()).await {
                            update::TickAction::None => continue,
                            update::TickAction::Notify(t) => (t, false),
                            update::TickAction::AppliedRestart(t) => (t, true),
                        };
                        let tgt = t_u.lock().unwrap().clone();
                        if let Some(t) = tgt {
                            if let Err(e) = c_u.send(&t, "", &text).await {
                                tracing::warn!("版本通知发送失败: {e}");
                            }
                        } else {
                            tracing::info!("有新版本但还没有会话目标可通知");
                        }
                        if restart {
                            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                            match update::trigger_restart_all() {
                                Ok(u) => tracing::info!("自动升级后重启服务: {}", u.join(" ")),
                                Err(e) => tracing::warn!("自动升级后重启失败: {e}"),
                            }
                        }
                    }
                });
            }
            let cfg2 = cfg.clone();
            let c2 = client.clone();
            let pend2 = pending.clone();
            tokio::spawn(async move {
                loop {
                    let mut inb = match tokio::select! {
                        m = rx.recv() => m,
                        _ = shutdown_requested() => None,
                    } {
                        Some(x) => x,
                        None => {
                            tracing::info!("退出信号/通道关闭：停止接收新消息，退出进程");
                            // 等在做/排队的在途回合收尾（最多 15s）——直接 exit 会把正在跑的回复静默杀掉
                            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                            while progress::any_running() && std::time::Instant::now() < deadline {
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                            if progress::any_running() {
                                tracing::warn!("仍有在途回合，15s 宽限到期，退出进程");
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            std::process::exit(0);
                        }
                    };
                    let sess0 = inb.target.session_key();
                    *last_target_u.lock().unwrap() = Some(inb.target.clone());
                    // 内联按钮点击（INTERACTION_CREATE）→ 直接答复审批 / 选择题
                    if let Some(click) = inb.click {
                        if let Some(pend) = pend2.lock().await.remove(&sess0) {
                            let done = pend.tx;
                            match &click {
                                approve::Click::Decision(d) => {
                                    tracing::info!(%sess0, "按钮审批: {d:?}");
                                    let _ = done.send(approve::Answer::Decision(*d));
                                    let text = match d {
                                        approve::Decision::AllowOnce => "✅ 已允许，开始执行。",
                                        approve::Decision::AllowAlways => "⭐ 已始终允许，之后该工具不再询问。",
                                        approve::Decision::Deny => "❌ 已拒绝执行。",
                                    };
                                    let _ = c2.send(&inb.target, "", text).await;
                                }
                                approve::Click::Choice(i) => {
                                    tracing::info!(%sess0, "按钮选择: {i}");
                                    let _ = done.send(approve::Answer::Choice(*i));
                                }
                            }
                        } else {
                            tracing::info!(%sess0, "按钮点击但当前没有待审批/待选择");
                        }
                        continue;
                    }
                    // 主人白名单（config.owners 非空时生效）
                    if !cfg2.owners.is_empty() && !cfg2.owners.iter().any(|o| o == &inb.sender) {
                        tracing::warn!(%sess0, "非主人消息已忽略: sender={}", inb.sender);
                        let _ = c2.send(&inb.target, &inb.msg_id, "⛔ 本机器人仅限主人使用。").await;
                        continue;
                    }
                    // /restart 自重启：写重启通知 + systemd-run 起独立临时 unit 延迟重启（避免自己杀自己）
                    if matches!(inb.content.trim(), "/restart" | "/重启") {
                        tracing::info!(%sess0, "收到 /restart，触发服务重启");
                        match trigger_self_restart(&inb.target.session_key()) {
                            Ok(_) => {
                                let _ = c2.send(&inb.target, &inb.msg_id, "♻️ 正在重启 lyzbot…（约 2 秒后重启，回来后会再发一条确认）").await;
                            }
                            Err(e) => {
                                let _ = c2.send(&inb.target, &inb.msg_id, &format!("重启失败: {e}")).await;
                            }
                        }
                        continue;
                    }
                    // /update 自升级（三通道共用 helper）：装完发回复再延迟重启
                    match maybe_handle_update_cmd(&cfg2, &inb.content).await {
                        UpdateCmdReply::NotCmd => {}
                        UpdateCmdReply::Text(r) => {
                            let _ = c2.send(&inb.target, &inb.msg_id, &r).await;
                            continue;
                        }
                        UpdateCmdReply::TextThenRestart(r) => {
                            let _ = c2.send(&inb.target, &inb.msg_id, &r).await;
                            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                            if let Err(e) = trigger_self_restart(&inb.target.session_key()) {
                                tracing::warn!(%sess0, "升级后触发重启失败: {e}");
                            }
                            continue;
                        }
                    }
                    // /stop 停止指令：中断本会话在跑的任务
                    if exec::is_stop_command(&inb.content) {
                        let n = exec_rx.abort_all(&sess0);
                        tracing::info!(session = %sess0, "收到中断指令（{}），abort {n} 个任务", inb.content.trim());
                        let msg = if n > 0 { "⏹ 已中断当前任务。" } else { "当前没有在执行的任务。" };
                        let _ = c2.send(&inb.target, &inb.msg_id, msg).await;
                        continue;
                    }
                    // /btw 旁路提问：不进历史、不打断在跑任务（inline 处理，不走会话串行队列）
                    if let Some(q) = exec::parse_btw(&inb.content) {
                        let reply_btw = if q.is_empty() {
                            exec::BTW_HELP.to_string()
                        } else {
                            match store::Store::open(&cfg2.db_path()) {
                                Ok(s) => match agents::side_question(&cfg2, &s, &sess0, &q).await {
                                    Ok(r) => r,
                                    Err(e) => format!("旁路提问出错: {e}"),
                                },
                                Err(e) => format!("旁路提问出错: {e}"),
                            }
                        };
                        let _ = c2.send(&inb.target, &inb.msg_id, &reply_btw).await;
                        continue;
                    }
                    // 内置会话命令：/new /help /undo /usage /status /skills /tools
                    if let Ok(st) = store::Store::open(&cfg2.db_path()) {
                        if let Some(reply) = exec::session_command(&inb.content, &st, &cfg2, &sess0) {
                            let _ = c2.send(&inb.target, &inb.msg_id, &reply).await;
                            continue;
                        }
                    }
                    // /model 切换模型
                    if let Some(reply) = model_command(&inb.content, &cfg2) {
                        let _ = c2.send(&inb.target, &inb.msg_id, &reply).await;
                        continue;
                    }
                    // /retry：撤掉上一轮并重发上一条用户消息
                    if inb.content.trim().eq_ignore_ascii_case("/retry") {
                        match store::Store::open(&cfg2.db_path())
                            .and_then(|st| st.pop_last_exchange(&sess0))
                        {
                            Ok(Some(prev)) => {
                                tracing::info!(%sess0, "/retry 重发上一条用户消息");
                                inb.content = prev;
                            }
                            Ok(None) => {
                                let _ = c2.send(&inb.target, &inb.msg_id, "没有可重试的上一条消息").await;
                                continue;
                            }
                            Err(e) => {
                                let _ = c2.send(&inb.target, &inb.msg_id, &format!("/retry 失败: {e}")).await;
                                continue;
                            }
                        }
                    }
                    // /compress：立即压缩历史为摘要
                    if inb.content.trim().eq_ignore_ascii_case("/compress") {
                        let reply = compress_command(&cfg2, &sess0).await;
                        let _ = c2.send(&inb.target, &inb.msg_id, &reply).await;
                        continue;
                    }
                    // /agents：本会话执行中的任务数
                    if inb.content.trim().eq_ignore_ascii_case("/agents") {
                        let n = exec_rx.count(&sess0);
                        let _ = c2
                            .send(&inb.target, &inb.msg_id, &format!("本会话运行/排队中的任务: {n} 个"))
                            .await;
                        continue;
                    }
                    // 待答项文字回答统一走 approve::take_pending_text（内部先取 kind 再进 if let，
                    // 避免 MutexGuard 临时量跨块持有导致自锁死锁——0.5.16 线上卡死根因）
                    if let Some(reply) = approve::take_pending_text(&pend2, &sess0, &inb.content, "").await {
                        let _ = c2.send(&inb.target, &inb.msg_id, &reply).await;
                        continue;
                    }
                    let cfg3 = cfg2.clone();
                    let c3 = c2.clone();
                    let pend3 = pend2.clone();
                    let exec3 = exec_rx.clone();
                    let tid = exec3.next_id();
                    let reg_session = inb.target.session_key();
                    // 静默看门狗（学 dsh progress-updates）：长回合每 ~3 分钟无输出 → 发一条进度，避免"假卡死"
                    {
                        let sess_w = reg_session.clone();
                        let c_w = c2.clone();
                        let tgt_w = inb.target.clone();
                        let mid_w = inb.msg_id.clone();
                        tokio::spawn(async move {
                            let quiet: u64 = std::env::var("LYZBOT_PROGRESS_QUIET_SECS")
                                .ok().and_then(|v| v.parse().ok()).unwrap_or(180);
                            let poll = (quiet / 6).clamp(1, 15);
                            let mut turn = None;
                            for _ in 0..30 {
                                tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
                                if let Some(e) = crate::progress::get(&sess_w) {
                                    turn = Some(e.turn);
                                    break;
                                }
                            }
                            let Some(turn) = turn else { return };
                            let mut last = std::time::Instant::now();
                            loop {
                                tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
                                match crate::progress::get(&sess_w) {
                                    Some(e) if e.turn == turn => {
                                        if last.elapsed().as_secs() >= quiet {
                                            last = std::time::Instant::now();
                                            let line = crate::progress::progress_line(&e);
                                            let _ = c_w.send(&tgt_w, &mid_w, &line).await;
                                        }
                                    }
                                    _ => return,
                                }
                            }
                        });
                    }
                    let jh = tokio::spawn(async move {
                        let session = inb.target.session_key();
                        let _reg = exec::UnregisterGuard { exec: exec3.clone(), session: session.clone(), id: tid };
                        // 同会话串行：拿到会话锁才开跑；上一条未完则排队
                        let slock = exec3.lock_for(&session);
                        let _sl = match slock.try_lock() {
                            Ok(g) => {
                                // 拿到锁=没有在跑的任务，丢弃可能残留的陈旧中途补充
                                let n = steer::clear(&session);
                                if n > 0 {
                                    tracing::warn!(%session, "丢弃 {n} 条陈旧中途补充");
                                }
                                g
                            }
                            Err(_) => {
                                // 中途插话：不排队，直接注入正在运行的任务
                                steer::push(&session, &inb.content);
                                tracing::info!(%session, "会话忙，已作为中途补充注入: {}", inb.content);
                                let _ = c3
                                    .send(&inb.target, &inb.msg_id, "⏳ 上一条还在执行，已把你的话作为中途补充注入（/stop 可中断）")
                                    .await;
                                return;
                            }
                        };
                        tracing::info!(%session, "收到: {}", &inb.content);
                        // QQ 语音（silk）自动转写成文字再交给模型
                        let user_text = crate::skills::expand_slash_skill(
                            &cfg3.skills_dir(),
                            maybe_transcribe_voice(&inb.content).await,
                        );
                        let store = match store::Store::open(&cfg3.db_path()) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!("store: {e}");
                                return;
                            }
                        };
                        let reg = match tools::ToolRegistry::discover(&cfg3.tools_dir()) {
                            Ok(r) => r,
                            Err(e) => {
                                tracing::error!("tools: {e}");
                                return;
                            }
                        };
                        let outbox = std::sync::Mutex::new(Vec::new());
                        let bg_jobs = std::sync::Mutex::new(Vec::new());
                        // 审批提示发送任务：agent 要确认时把提示发到当前聊天（❓ 文字审批，不用原生按钮卡片）
                        let (ntx, mut nrx) = tokio::sync::mpsc::channel::<approve::Prompt>(4);
                        {
                            let c4 = c3.clone();
                            let t4 = inb.target.clone();
                            let m4 = inb.msg_id.clone();
                            tokio::spawn(async move {
                                while let Some(p) = nrx.recv().await {
                                    let r = match p {
                                        approve::Prompt::Approval { text } => {
                                            // ❓ 文本审批（编号选项），不用 QQ 原生按钮卡片
                                            let msg = approve::approval_prompt_text(&text);
                                            c4.send(&t4, &m4, &msg).await
                                        }
                                        approve::Prompt::Ask { question, options } => {
                                            let msg = approve::ask_prompt_text(&question, &options);
                                            c4.send(&t4, &m4, &msg).await
                                        }
                                        approve::Prompt::AskMulti { question, options } => {
                                            let txt = approve::multi_prompt_text(&question, &options);
                                            c4.send(&t4, &m4, &txt).await
                                        }
                                    };
                                    if let Err(e) = r {
                                        tracing::error!("审批提示发送失败: {e}");
                                    }
                                }
                            });
                        }
                        let approver = approve::Approver { session: session.clone(), pending: pend3, notify: ntx };
                        let agent = agents::Agent { cfg: &cfg3, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: false, observer: None, approve: Some(&approver) };
                        let mut reply = match agent.run(&session, &user_text).await {
                            Ok(r) => r,
                            Err(e) => format!("出错: {e}"),
                        };
                        reply = apply_goal_markers(&store, &session, reply);
                        // 收尾时若还有中途补充（恰在 agent 收尾后到达），仍持锁继续跑，避免丢失
                        while let Some(extra) = steer::take(&session) {
                            tracing::info!(%session, "收尾时消费中途补充: {}", extra.chars().take(60).collect::<String>());
                            let r2 = match agent.run(&session, &format!("[用户中途补充] {extra}")).await {
                                Ok(r) => r,
                                Err(e) => format!("出错: {e}"),
                            };
                            if !reply.is_empty() {
                                reply.push('\n');
                            }
                            reply.push_str(&r2);
                        }
                        let (text, mut media) = split_media(&reply);
                        media.extend(outbox.into_inner().unwrap());
                        if !text.is_empty() {
                            if let Err(e) = c3.send(&inb.target, &inb.msg_id, &text).await {
                                tracing::error!("send: {e}");
                            }
                        }
                        for p in media {
                            if let Err(e) = c3.send_media(&inb.target, &inb.msg_id, &p).await {
                                tracing::error!("send_media {p}: {e}");
                                let _ = c3
                                    .send(&inb.target, &inb.msg_id, &format!("[附件发送失败: {p} — {e}]"))
                                    .await;
                            }
                        }
                        // terminal background 任务完成 → 推送到会话
                        for j in bg_jobs.into_inner().unwrap() {
                            let c5 = c3.clone();
                            let t5 = inb.target.clone();
                            let cfg5 = cfg3.clone();
                            let ex5 = exec3.clone();
                            tokio::spawn(async move { watch_bg_job_qq(&c5, &t5, j, &cfg5, &ex5).await; });
                        }
                        // 后台子代理还没跑完 → 起 watcher，完成后发回会话
                        if subagents::running(&session) > 0 {
                            let c6 = c3.clone();
                            let t6 = inb.target.clone();
                            let s6 = session.clone();
                            let cfg6 = cfg3.clone();
                            let ex6 = exec3.clone();
                            tokio::spawn(async move {
                                watch_subagents_qq(&c6, &t6, &s6, &cfg6, &ex6).await;
                            });
                        }
                        // agent 回合里跑过 `lyzbot update`：回复已发出，现在重启服务生效
                        maybe_restart_after_turn("qq").await;
                    });
                    exec_rx.register(&reg_session, tid, jh.abort_handle());
                }
            });

            // cron tick：本进程只跑 target 以 qq: 开头的任务
            {
                let cfgc = cfg.clone();
                let c = client.clone();
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(20));
                    loop {
                        tick.tick().await;
                        if let Err(e) = run_cron_qq(&cfgc, &c).await {
                            tracing::error!("cron: {e:#}");
                        }
                        if let Err(e) = run_cron_local(&cfgc).await {
                            tracing::error!("cron local: {e:#}");
                        }
                    }
                });
            }

            client.run(tx).await?;
        }
        Cmd::Wecom => {
            update::mark_started(&config::home_dir_default());
            lessons::ensure_draft_timer_quiet();
            incidents::spawn_hang_watchdog("wecom");
            let cfg = Arc::new(config::Config::load()?);
            let wcfg = cfg
                .wecom
                .clone()
                .ok_or_else(|| anyhow::anyhow!("config 里缺少 [wecom] 段"))?;
            let client = Arc::new(channel::wecom::WecomClient::new(wcfg));
            // 上次 /restart 重启回来 → 发确认（企微要等长连接订阅成功，轮询重试）
            if let Some(t) = take_restart_notify("wecom:") {
                if let Some(target) = channel::wecom::Target::parse(&t) {
                    let c = client.clone();
                    tokio::spawn(async move {
                        for _ in 0..30 {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            if c.send_proactive(&target, "✅ lyzbot 已重启，服务恢复正常。").await.is_ok() {
                                tracing::info!("重启确认已发送(企微) → {t}");
                                break;
                            }
                        }
                    });
                }
            }
            let (tx, mut rx) = tokio::sync::mpsc::channel::<channel::wecom::Inbound>(64);

            // 审批通道（同 QQ）
            let pending: approve::Pending = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
            let exec_rx = exec::SessionExec::new();
            respawn_bg_watchers_wecom(&cfg, &client, &exec_rx);
            respawn_subagents_wecom(&cfg, &client, &exec_rx);
            respawn_outbox_wecom(&client, &cfg);

            // /goal 自动续跑驱动（学 dsh goal-round-driver）：armed+active 且该会话空闲 → 起一轮
            {
                let cfg_g = cfg.clone();
                let c_g = client.clone();
                let exec_g = exec_rx.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_GOAL_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(20u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        for sess in crate::goals::armed_sessions() {
                            if !sess.starts_with("wecom:") {
                                continue;
                            }
                            let slock = exec_g.lock_for(&sess);
                            let Ok(_g) = slock.try_lock() else { continue };
                            if let Some(reply) = goal_round_turn(&cfg_g, &sess).await {
                                if let Some(t) = channel::wecom::Target::parse(&sess) {
                                    if let Err(e) = c_g.send_proactive(&t, &reply).await {
                                        tracing::warn!(%sess, "goal 续跑回复发送失败: {e}");
                                    }
                                }
                            }
                        }
                    }
                });
            }
            // 技能复盘提醒：后台复盘真改了技能 → 发一条短消息告诉用户（review::take_notices）
            {
                let c_n = client.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_NOTICE_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(5u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        for (sess, text) in crate::review::take_notices("wecom:") {
                            if let Some(t) = channel::wecom::Target::parse(&sess) {
                                if let Err(e) = c_n.send_proactive(&t, &text).await {
                                    tracing::warn!(%sess, "技能复盘提醒发送失败: {e}");
                                }
                            }
                        }
                    }
                });
            }
            // /update 版本检查 ticker（企微）
            let last_target_u: Arc<std::sync::Mutex<Option<channel::wecom::Target>>> =
                Arc::new(std::sync::Mutex::new(None));
            {
                let cfg_u = cfg.clone();
                let c_u = client.clone();
                let t_u = last_target_u.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_UPDATE_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(600u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        let (text, restart) = match update::tick(&cfg_u, &config::home_dir_default()).await {
                            update::TickAction::None => continue,
                            update::TickAction::Notify(t) => (t, false),
                            update::TickAction::AppliedRestart(t) => (t, true),
                        };
                        let tgt = t_u.lock().unwrap().clone();
                        if let Some(t) = tgt {
                            if let Err(e) = c_u.send_proactive(&t, &text).await {
                                tracing::warn!("版本通知发送失败(企微): {e}");
                            }
                        } else {
                            tracing::info!("有新版本但还没有会话目标可通知");
                        }
                        if restart {
                            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                            match update::trigger_restart_all() {
                                Ok(u) => tracing::info!("自动升级后重启服务: {}", u.join(" ")),
                                Err(e) => tracing::warn!("自动升级后重启失败: {e}"),
                            }
                        }
                    }
                });
            }
            let cfg2 = cfg.clone();
            let c2 = client.clone();
            let pend2 = pending.clone();
            tokio::spawn(async move {
                loop {
                    let mut inb = match tokio::select! {
                        m = rx.recv() => m,
                        _ = shutdown_requested() => None,
                    } {
                        Some(x) => x,
                        None => {
                            tracing::info!("退出信号/通道关闭：停止接收新消息，退出进程");
                            // 等在做/排队的在途回合收尾（最多 15s）——直接 exit 会把正在跑的回复静默杀掉
                            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                            while progress::any_running() && std::time::Instant::now() < deadline {
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                            if progress::any_running() {
                                tracing::warn!("仍有在途回合，15s 宽限到期，退出进程");
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            std::process::exit(0);
                        }
                    };
                    let sess0 = inb.target.session_key();
                    *last_target_u.lock().unwrap() = Some(inb.target.clone());
                    // 模板卡片按钮点击（template_card_event）→ 直接答复审批 / 选择题（卡片已由通道层更新）
                    if let Some(click) = inb.click {
                        if let Some(pend) = pend2.lock().await.remove(&sess0) {
                            let done = pend.tx;
                            let ans = match &click {
                                approve::Click::Decision(d) => {
                                    tracing::info!(%sess0, "企微按钮审批: {d:?}");
                                    approve::Answer::Decision(*d)
                                }
                                approve::Click::Choice(i) => {
                                    tracing::info!(%sess0, "企微按钮选择: {i}");
                                    approve::Answer::Choice(*i)
                                }
                            };
                            let _ = done.send(ans);
                        } else {
                            tracing::info!(%sess0, "企微按钮点击但当前没有待审批/待选择");
                        }
                        continue;
                    }
                    // 主人白名单（config.owners 非空时生效）
                    if !cfg2.owners.is_empty() && !cfg2.owners.iter().any(|o| o == &inb.sender) {
                        tracing::warn!(%sess0, "非主人消息已忽略(企微): sender={}", inb.sender);
                        let _ = c2.respond(&inb.req_id, "⛔ 本机器人仅限主人使用。").await;
                        continue;
                    }
                    // /restart 自重启（同 QQ）
                    if matches!(inb.content.trim(), "/restart" | "/重启") {
                        tracing::info!(%sess0, "收到 /restart，触发服务重启(企微)");
                        match trigger_self_restart(&inb.target.session_key()) {
                            Ok(_) => {
                                let _ = c2.respond(&inb.req_id, "♻️ 正在重启 lyzbot…（约 2 秒后重启，回来后会再发一条确认）").await;
                            }
                            Err(e) => {
                                let _ = c2.respond(&inb.req_id, &format!("重启失败: {e}")).await;
                            }
                        }
                        continue;
                    }
                    // /update 自升级（同 QQ，企微）
                    match maybe_handle_update_cmd(&cfg2, &inb.content).await {
                        UpdateCmdReply::NotCmd => {}
                        UpdateCmdReply::Text(r) => {
                            let _ = c2.respond(&inb.req_id, &r).await;
                            continue;
                        }
                        UpdateCmdReply::TextThenRestart(r) => {
                            let _ = c2.respond(&inb.req_id, &r).await;
                            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                            if let Err(e) = trigger_self_restart(&inb.target.session_key()) {
                                tracing::warn!(%sess0, "升级后触发重启失败(企微): {e}");
                            }
                            continue;
                        }
                    }
                    // /stop 停止指令：中断本会话在跑的任务
                    if exec::is_stop_command(&inb.content) {
                        let n = exec_rx.abort_all(&sess0);
                        tracing::info!(session = %sess0, "收到中断指令（{}），abort {n} 个任务", inb.content.trim());
                        let msg = if n > 0 { "⏹ 已中断当前任务。" } else { "当前没有在执行的任务。" };
                        let _ = c2.respond(&inb.req_id, msg).await;
                        continue;
                    }
                    // /btw 旁路提问：不进历史、不打断在跑任务（inline 处理，不走会话串行队列）
                    if let Some(q) = exec::parse_btw(&inb.content) {
                        let reply_btw = if q.is_empty() {
                            exec::BTW_HELP.to_string()
                        } else {
                            match store::Store::open(&cfg2.db_path()) {
                                Ok(s) => match agents::side_question(&cfg2, &s, &sess0, &q).await {
                                    Ok(r) => r,
                                    Err(e) => format!("旁路提问出错: {e}"),
                                },
                                Err(e) => format!("旁路提问出错: {e}"),
                            }
                        };
                        let _ = c2.respond(&inb.req_id, &reply_btw).await;
                        continue;
                    }
                    // 内置会话命令：/new /help /undo /usage /status /skills /tools
                    if let Ok(st) = store::Store::open(&cfg2.db_path()) {
                        if let Some(reply) = exec::session_command(&inb.content, &st, &cfg2, &sess0) {
                            let _ = c2.respond(&inb.req_id, &reply).await;
                            continue;
                        }
                    }
                    // /model 切换模型
                    if let Some(reply) = model_command(&inb.content, &cfg2) {
                        let _ = c2.respond(&inb.req_id, &reply).await;
                        continue;
                    }
                    // /retry：撤掉上一轮并重发上一条用户消息
                    if inb.content.trim().eq_ignore_ascii_case("/retry") {
                        match store::Store::open(&cfg2.db_path())
                            .and_then(|st| st.pop_last_exchange(&sess0))
                        {
                            Ok(Some(prev)) => {
                                tracing::info!(%sess0, "/retry 重发上一条用户消息");
                                inb.content = prev;
                            }
                            Ok(None) => {
                                let _ = c2.respond(&inb.req_id, "没有可重试的上一条消息").await;
                                continue;
                            }
                            Err(e) => {
                                let _ = c2.respond(&inb.req_id, &format!("/retry 失败: {e}")).await;
                                continue;
                            }
                        }
                    }
                    // /compress：立即压缩历史为摘要
                    if inb.content.trim().eq_ignore_ascii_case("/compress") {
                        let reply = compress_command(&cfg2, &sess0).await;
                        let _ = c2.respond(&inb.req_id, &reply).await;
                        continue;
                    }
                    // /agents：本会话执行中的任务数
                    if inb.content.trim().eq_ignore_ascii_case("/agents") {
                        let n = exec_rx.count(&sess0);
                        let _ = c2.respond(&inb.req_id, &format!("本会话运行/排队中的任务: {n} 个")).await;
                        continue;
                    }
                    // 待答项文字回答统一走 approve::take_pending_text（内部先取 kind 再进 if let，
                    // 避免 MutexGuard 临时量跨块持有导致自锁死锁——0.5.16 线上卡死根因）
                    if let Some(reply) = approve::take_pending_text(&pend2, &sess0, &inb.content, "企微").await {
                        let _ = c2.respond(&inb.req_id, &reply).await;
                        continue;
                    }
                    let cfg3 = cfg2.clone();
                    let c3 = c2.clone();
                    let pend3 = pend2.clone();
                    let exec3 = exec_rx.clone();
                    let tid = exec3.next_id();
                    let reg_session = inb.target.session_key();
                    // 静默看门狗（学 dsh progress-updates）：长回合每 ~3 分钟无输出 → 发一条进度，避免"假卡死"
                    {
                        let sess_w = reg_session.clone();
                        let c_w = c2.clone();
                        let rq_w = inb.req_id.clone();
                        tokio::spawn(async move {
                            let quiet: u64 = std::env::var("LYZBOT_PROGRESS_QUIET_SECS")
                                .ok().and_then(|v| v.parse().ok()).unwrap_or(180);
                            let poll = (quiet / 6).clamp(1, 15);
                            let mut turn = None;
                            for _ in 0..30 {
                                tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
                                if let Some(e) = crate::progress::get(&sess_w) {
                                    turn = Some(e.turn);
                                    break;
                                }
                            }
                            let Some(turn) = turn else { return };
                            let mut last = std::time::Instant::now();
                            loop {
                                tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
                                match crate::progress::get(&sess_w) {
                                    Some(e) if e.turn == turn => {
                                        if last.elapsed().as_secs() >= quiet {
                                            last = std::time::Instant::now();
                                            let line = crate::progress::progress_line(&e);
                                            let _ = c_w.respond(&rq_w, &line).await;
                                        }
                                    }
                                    _ => return,
                                }
                            }
                        });
                    }
                    let jh = tokio::spawn(async move {
                        let session = inb.target.session_key();
                        let _reg = exec::UnregisterGuard { exec: exec3.clone(), session: session.clone(), id: tid };
                        // 同会话串行：拿到会话锁才开跑；上一条未完则排队
                        let slock = exec3.lock_for(&session);
                        let _sl = match slock.try_lock() {
                            Ok(g) => {
                                let n = steer::clear(&session);
                                if n > 0 {
                                    tracing::warn!(%session, "丢弃 {n} 条陈旧中途补充");
                                }
                                g
                            }
                            Err(_) => {
                                steer::push(&session, &inb.content);
                                tracing::info!(%session, "会话忙，已作为中途补充注入[企微]: {}", inb.content);
                                let _ = c3
                                    .respond(&inb.req_id, "⏳ 上一条还在执行，已把你的话作为中途补充注入（/stop 可中断）")
                                    .await;
                                return;
                            }
                        };
                        tracing::info!(%session, "收到[企微]: {}", &inb.content);
                        let store = match store::Store::open(&cfg3.db_path()) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!("store: {e}");
                                return;
                            }
                        };
                        let reg = match tools::ToolRegistry::discover(&cfg3.tools_dir()) {
                            Ok(r) => r,
                            Err(e) => {
                                tracing::error!("tools: {e}");
                                return;
                            }
                        };
                        let outbox = std::sync::Mutex::new(Vec::new());
                        let bg_jobs = std::sync::Mutex::new(Vec::new());
                        // 审批提示发送任务：企微也统一发 ❓ 文字选择题（不再发按钮卡片）
                        let (ntx, mut nrx) = tokio::sync::mpsc::channel::<approve::Prompt>(4);
                        {
                            let c4 = c3.clone();
                            let req4 = inb.req_id.clone();
                            tokio::spawn(async move {
                                while let Some(p) = nrx.recv().await {
                                    let r = match p {
                                        approve::Prompt::Approval { text } => {
                                            // ❓ 文本审批（编号选项），不用企微原生审批卡片
                                            let msg = approve::approval_prompt_text(&text);
                                            c4.respond(&req4, &msg).await
                                        }
                                        approve::Prompt::Ask { question, options } => {
                                            let msg = approve::ask_prompt_text(&question, &options);
                                            c4.respond(&req4, &msg).await
                                        }
                                        approve::Prompt::AskMulti { question, options } => {
                                            let txt = approve::multi_prompt_text(&question, &options);
                                            c4.respond(&req4, &txt).await
                                        }
                                    };
                                    if let Err(e) = r {
                                        tracing::error!("企微审批卡片发送失败: {e}");
                                    }
                                }
                            });
                        }
                        let approver = approve::Approver { session: session.clone(), pending: pend3, notify: ntx };
                        let agent = agents::Agent { cfg: &cfg3, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: false, observer: None, approve: Some(&approver) };
                        let user_text = crate::skills::expand_slash_skill(&cfg3.skills_dir(), inb.content.clone());
                        let mut reply = match agent.run(&session, &user_text).await {
                            Ok(r) => r,
                            Err(e) => format!("出错: {e}"),
                        };
                        reply = apply_goal_markers(&store, &session, reply);
                        // 收尾时若还有中途补充（恰在 agent 收尾后到达），仍持锁继续跑，避免丢失
                        while let Some(extra) = steer::take(&session) {
                            tracing::info!(%session, "收尾时消费中途补充[企微]: {}", extra.chars().take(60).collect::<String>());
                            let r2 = match agent.run(&session, &format!("[用户中途补充] {extra}")).await {
                                Ok(r) => r,
                                Err(e) => format!("出错: {e}"),
                            };
                            if !reply.is_empty() {
                                reply.push('\n');
                            }
                            reply.push_str(&r2);
                        }
                        let (text, mut media) = split_media(&reply);
                        media.extend(outbox.into_inner().unwrap());
                        let outbox_dir = crate::config::data_dir();
                        let target_key = inb.target.session_key();
                        if !text.is_empty() {
                            if let Err(e) = c3.respond(&inb.req_id, &text).await {
                                // respond 内部已尝试「被动失败→主动消息」兜底；这里再失败就落 outbox 定时重投
                                tracing::error!("企微回复失败（入 outbox 重投）: {e}");
                                if let Err(e2) = crate::outbox::enqueue(&outbox_dir, "wecom", &target_key, &text) {
                                    tracing::error!("outbox 入队失败: {e2}");
                                }
                            }
                        }
                        for p in media {
                            if let Err(e) = c3.send_media(&inb.req_id, &p).await {
                                tracing::error!("企微发附件 {p}: {e}");
                                if let Err(e2) = c3.send_media_proactive(&inb.target, &p).await {
                                    tracing::error!("企微主动发附件 {p} 也失败: {e2}");
                                    let _ = c3.respond(&inb.req_id, &format!("[附件发送失败: {p} — {e}]")).await;
                                }
                            }
                        }
                        // terminal background 任务完成 → 主动推送到会话
                        for j in bg_jobs.into_inner().unwrap() {
                            let c5 = c3.clone();
                            let t5 = inb.target.clone();
                            let cfg5 = cfg3.clone();
                            let ex5 = exec3.clone();
                            tokio::spawn(async move { watch_bg_job_wecom(&c5, &t5, j, &cfg5, &ex5).await; });
                        }
                        // 后台子代理还没跑完 → 起 watcher，完成后发回会话
                        if subagents::running(&session) > 0 {
                            let c6 = c3.clone();
                            let t6 = inb.target.clone();
                            let s6 = session.clone();
                            let cfg6 = cfg3.clone();
                            let ex6 = exec3.clone();
                            tokio::spawn(async move {
                                watch_subagents_wecom(&c6, &t6, &s6, &cfg6, &ex6).await;
                            });
                        }
                        // agent 回合里跑过 `lyzbot update`：回复已发出，现在重启服务生效
                        maybe_restart_after_turn("wecom").await;
                    });
                    exec_rx.register(&reg_session, tid, jh.abort_handle());
                }
            });

            // cron tick：本进程只跑 target 以 wecom: 开头的任务
            {
                let cfgc = cfg.clone();
                let c = client.clone();
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(20));
                    loop {
                        tick.tick().await;
                        if let Err(e) = run_cron_wecom(&cfgc, &c).await {
                            tracing::error!("cron: {e:#}");
                        }
                        if let Err(e) = run_cron_local(&cfgc).await {
                            tracing::error!("cron local: {e:#}");
                        }
                    }
                });
            }

            client.run(tx).await?;
        }
        Cmd::Weixin { sub } => {
            update::mark_started(&config::home_dir_default());
            lessons::ensure_draft_timer_quiet();
            incidents::spawn_hang_watchdog("weixin");
            let cfg = Arc::new(config::Config::load()?);
            let wcfg = cfg.weixin.clone().unwrap_or_default();
            let client = Arc::new(channel::weixin::WeixinClient::new(wcfg));
            if matches!(sub, Some(WeixinCmd::Login)) {
                client.login().await?;
                return Ok(());
            }
            if !client.has_session() {
                anyhow::bail!(
                    "尚未绑定微信：先运行 `lyzbot --profile weixin weixin login`（手机微信打开链接确认）"
                );
            }
            // 上次 /restart 重启回来 → 发确认
            if let Some(t) = take_restart_notify("weixin:") {
                if let Some(target) = channel::weixin::Target::parse(&t) {
                    let c = client.clone();
                    tokio::spawn(async move {
                        for _ in 0..30 {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            if c.send_proactive(&target, "✅ lyzbot 已重启，服务恢复正常。").await.is_ok() {
                                tracing::info!("重启确认已发送(微信) → {t}");
                                break;
                            }
                        }
                    });
                }
            }
            let (tx, mut rx) = tokio::sync::mpsc::channel::<channel::weixin::Inbound>(64);

            let pending: approve::Pending = Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));
            let exec_rx = exec::SessionExec::new();
            respawn_bg_watchers_weixin(&cfg, &client, &exec_rx);
            respawn_subagents_weixin(&cfg, &client, &exec_rx);

            // /goal 自动续跑驱动（学 dsh goal-round-driver）：armed+active 且该会话空闲 → 起一轮
            {
                let cfg_g = cfg.clone();
                let c_g = client.clone();
                let exec_g = exec_rx.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_GOAL_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(20u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        for sess in crate::goals::armed_sessions() {
                            if !sess.starts_with("weixin:") {
                                continue;
                            }
                            let slock = exec_g.lock_for(&sess);
                            let Ok(_g) = slock.try_lock() else { continue };
                            if let Some(reply) = goal_round_turn(&cfg_g, &sess).await {
                                if let Some(t) = channel::weixin::Target::parse(&sess) {
                                    if let Err(e) = c_g.send_proactive(&t, &reply).await {
                                        tracing::warn!(%sess, "goal 续跑回复发送失败: {e}");
                                    }
                                }
                            }
                        }
                    }
                });
            }
            // 技能复盘提醒：后台复盘真改了技能 → 发一条短消息告诉用户（review::take_notices）
            {
                let c_n = client.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_NOTICE_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(5u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        for (sess, text) in crate::review::take_notices("weixin:") {
                            if let Some(t) = channel::weixin::Target::parse(&sess) {
                                if let Err(e) = c_n.send_proactive(&t, &text).await {
                                    tracing::warn!(%sess, "技能复盘提醒发送失败: {e}");
                                }
                            }
                        }
                    }
                });
            }
            // /update 版本检查 ticker（微信）
            let last_target_u: Arc<std::sync::Mutex<Option<channel::weixin::Target>>> =
                Arc::new(std::sync::Mutex::new(None));
            {
                let cfg_u = cfg.clone();
                let c_u = client.clone();
                let t_u = last_target_u.clone();
                tokio::spawn(async move {
                    let tick = std::env::var("LYZBOT_UPDATE_TICK_SECS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(600u64).max(1);
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(tick)).await;
                        let (text, restart) = match update::tick(&cfg_u, &config::home_dir_default()).await {
                            update::TickAction::None => continue,
                            update::TickAction::Notify(t) => (t, false),
                            update::TickAction::AppliedRestart(t) => (t, true),
                        };
                        let tgt = t_u.lock().unwrap().clone();
                        if let Some(t) = tgt {
                            if let Err(e) = c_u.send_proactive(&t, &text).await {
                                tracing::warn!("版本通知发送失败(微信): {e}");
                            }
                        } else {
                            tracing::info!("有新版本但还没有会话目标可通知");
                        }
                        if restart {
                            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
                            match update::trigger_restart_all() {
                                Ok(u) => tracing::info!("自动升级后重启服务: {}", u.join(" ")),
                                Err(e) => tracing::warn!("自动升级后重启失败: {e}"),
                            }
                        }
                    }
                });
            }
            let cfg2 = cfg.clone();
            let c2 = client.clone();
            let pend2 = pending.clone();
            tokio::spawn(async move {
                loop {
                    let mut inb = match tokio::select! {
                        m = rx.recv() => m,
                        _ = shutdown_requested() => None,
                    } {
                        Some(x) => x,
                        None => {
                            tracing::info!("退出信号/通道关闭：停止接收新消息，退出进程");
                            // 等在做/排队的在途回合收尾（最多 15s）——直接 exit 会把正在跑的回复静默杀掉
                            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                            while progress::any_running() && std::time::Instant::now() < deadline {
                                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            }
                            if progress::any_running() {
                                tracing::warn!("仍有在途回合，15s 宽限到期，退出进程");
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                            std::process::exit(0);
                        }
                    };
                    let sess0 = inb.target.session_key();
                    *last_target_u.lock().unwrap() = Some(inb.target.clone());
                    // 主人白名单（config.owners 非空时生效）
                    if !cfg2.owners.is_empty() && !cfg2.owners.iter().any(|o| o == &inb.sender) {
                        tracing::warn!(%sess0, "非主人消息已忽略(微信): sender={}", inb.sender);
                        let _ = c2.respond(&inb.target, &inb.context_token, "⛔ 本机器人仅限主人使用。").await;
                        continue;
                    }
                    // /restart 自重启
                    if matches!(inb.content.trim(), "/restart" | "/重启") {
                        tracing::info!(%sess0, "收到 /restart，触发服务重启(微信)");
                        match trigger_self_restart(&inb.target.session_key()) {
                            Ok(_) => {
                                let _ = c2.respond(&inb.target, &inb.context_token, "♻️ 正在重启 lyzbot…（约 2 秒后重启，回来后会再发一条确认）").await;
                            }
                            Err(e) => {
                                let _ = c2.respond(&inb.target, &inb.context_token, &format!("重启失败: {e}")).await;
                            }
                        }
                        continue;
                    }
                    // /update 自升级（同 QQ，微信）
                    match maybe_handle_update_cmd(&cfg2, &inb.content).await {
                        UpdateCmdReply::NotCmd => {}
                        UpdateCmdReply::Text(r) => {
                            let _ = c2.respond(&inb.target, &inb.context_token, &r).await;
                            continue;
                        }
                        UpdateCmdReply::TextThenRestart(r) => {
                            let _ = c2.respond(&inb.target, &inb.context_token, &r).await;
                            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                            if let Err(e) = trigger_self_restart(&inb.target.session_key()) {
                                tracing::warn!(%sess0, "升级后触发重启失败(微信): {e}");
                            }
                            continue;
                        }
                    }
                    // /stop 停止指令：中断本会话在跑的任务
                    if exec::is_stop_command(&inb.content) {
                        let n = exec_rx.abort_all(&sess0);
                        tracing::info!(session = %sess0, "收到中断指令（{}），abort {n} 个任务", inb.content.trim());
                        let msg = if n > 0 { "⏹ 已中断当前任务。" } else { "当前没有在执行的任务。" };
                        let _ = c2.respond(&inb.target, &inb.context_token, msg).await;
                        continue;
                    }
                    // /btw 旁路提问：不进历史、不打断在跑任务（inline 处理，不走会话串行队列）
                    if let Some(q) = exec::parse_btw(&inb.content) {
                        let reply_btw = if q.is_empty() {
                            exec::BTW_HELP.to_string()
                        } else {
                            match store::Store::open(&cfg2.db_path()) {
                                Ok(s) => match agents::side_question(&cfg2, &s, &sess0, &q).await {
                                    Ok(r) => r,
                                    Err(e) => format!("旁路提问出错: {e}"),
                                },
                                Err(e) => format!("旁路提问出错: {e}"),
                            }
                        };
                        let _ = c2.respond(&inb.target, &inb.context_token, &reply_btw).await;
                        continue;
                    }
                    // 内置会话命令：/new /help /undo /usage /status /skills /tools
                    if let Ok(st) = store::Store::open(&cfg2.db_path()) {
                        if let Some(reply) = exec::session_command(&inb.content, &st, &cfg2, &sess0) {
                            let _ = c2.respond(&inb.target, &inb.context_token, &reply).await;
                            continue;
                        }
                    }
                    // /model 切换模型
                    if let Some(reply) = model_command(&inb.content, &cfg2) {
                        let _ = c2.respond(&inb.target, &inb.context_token, &reply).await;
                        continue;
                    }
                    // /retry：撤掉上一轮并重发上一条用户消息
                    if inb.content.trim().eq_ignore_ascii_case("/retry") {
                        match store::Store::open(&cfg2.db_path())
                            .and_then(|st| st.pop_last_exchange(&sess0))
                        {
                            Ok(Some(prev)) => {
                                tracing::info!(%sess0, "/retry 重发上一条用户消息");
                                inb.content = prev;
                            }
                            Ok(None) => {
                                let _ = c2.respond(&inb.target, &inb.context_token, "没有可重试的上一条消息").await;
                                continue;
                            }
                            Err(e) => {
                                let _ = c2.respond(&inb.target, &inb.context_token, &format!("/retry 失败: {e}")).await;
                                continue;
                            }
                        }
                    }
                    // /compress：立即压缩历史为摘要
                    if inb.content.trim().eq_ignore_ascii_case("/compress") {
                        let reply = compress_command(&cfg2, &sess0).await;
                        let _ = c2.respond(&inb.target, &inb.context_token, &reply).await;
                        continue;
                    }
                    // /agents：本会话执行中的任务数
                    if inb.content.trim().eq_ignore_ascii_case("/agents") {
                        let n = exec_rx.count(&sess0);
                        let _ = c2.respond(&inb.target, &inb.context_token, &format!("本会话运行/排队中的任务: {n} 个")).await;
                        continue;
                    }
                    // 待答项文字回答统一走 approve::take_pending_text（内部先取 kind 再进 if let，
                    // 避免 MutexGuard 临时量跨块持有导致自锁死锁——0.5.16 线上卡死根因）
                    if let Some(reply) = approve::take_pending_text(&pend2, &sess0, &inb.content, "微信").await {
                        let _ = c2.respond(&inb.target, &inb.context_token, &reply).await;
                        continue;
                    }
                    let cfg3 = cfg2.clone();
                    let c3 = c2.clone();
                    let pend3 = pend2.clone();
                    let exec3 = exec_rx.clone();
                    let tid = exec3.next_id();
                    let reg_session = inb.target.session_key();
                    // 静默看门狗（学 dsh progress-updates）：长回合每 ~3 分钟无输出 → 发一条进度，避免"假卡死"
                    {
                        let sess_w = reg_session.clone();
                        let c_w = c2.clone();
                        let tgt_w = inb.target.clone();
                        let ctx_w = inb.context_token.clone();
                        tokio::spawn(async move {
                            let quiet: u64 = std::env::var("LYZBOT_PROGRESS_QUIET_SECS")
                                .ok().and_then(|v| v.parse().ok()).unwrap_or(180);
                            let poll = (quiet / 6).clamp(1, 15);
                            let mut turn = None;
                            for _ in 0..30 {
                                tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
                                if let Some(e) = crate::progress::get(&sess_w) {
                                    turn = Some(e.turn);
                                    break;
                                }
                            }
                            let Some(turn) = turn else { return };
                            let mut last = std::time::Instant::now();
                            loop {
                                tokio::time::sleep(std::time::Duration::from_secs(poll)).await;
                                match crate::progress::get(&sess_w) {
                                    Some(e) if e.turn == turn => {
                                        if last.elapsed().as_secs() >= quiet {
                                            last = std::time::Instant::now();
                                            let line = crate::progress::progress_line(&e);
                                            let _ = c_w.respond(&tgt_w, &ctx_w, &line).await;
                                        }
                                    }
                                    _ => return,
                                }
                            }
                        });
                    }
                    let jh = tokio::spawn(async move {
                        let session = inb.target.session_key();
                        let _reg = exec::UnregisterGuard { exec: exec3.clone(), session: session.clone(), id: tid };
                        // 同会话串行：拿到会话锁才开跑；上一条未完则排队
                        let slock = exec3.lock_for(&session);
                        let _sl = match slock.try_lock() {
                            Ok(g) => {
                                let n = steer::clear(&session);
                                if n > 0 {
                                    tracing::warn!(%session, "丢弃 {n} 条陈旧中途补充");
                                }
                                g
                            }
                            Err(_) => {
                                steer::push(&session, &inb.content);
                                tracing::info!(%session, "会话忙，已作为中途补充注入[微信]: {}", inb.content);
                                let _ = c3
                                    .respond(&inb.target, &inb.context_token, "⏳ 上一条还在执行，已把你的话作为中途补充注入（/stop 可中断）")
                                    .await;
                                return;
                            }
                        };
                        tracing::info!(%session, "收到[微信]: {}", &inb.content);
                        let store = match store::Store::open(&cfg3.db_path()) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!("store: {e}");
                                return;
                            }
                        };
                        let reg = match tools::ToolRegistry::discover(&cfg3.tools_dir()) {
                            Ok(r) => r,
                            Err(e) => {
                                tracing::error!("tools: {e}");
                                return;
                            }
                        };
                        let outbox = std::sync::Mutex::new(Vec::new());
                        let bg_jobs = std::sync::Mutex::new(Vec::new());
                        // 审批提示发送任务：微信无按钮卡片，发纯文本（回复 允许/拒绝 或数字选择）
                        let (ntx, mut nrx) = tokio::sync::mpsc::channel::<approve::Prompt>(4);
                        {
                            let c4 = c3.clone();
                            let t4 = inb.target.clone();
                            let ctx4 = inb.context_token.clone();
                            tokio::spawn(async move {
                                while let Some(p) = nrx.recv().await {
                                    let r = match p {
                                        approve::Prompt::Approval { text } => {
                                            let msg = approve::approval_prompt_text(&text);
                                            c4.respond(&t4, &ctx4, &msg).await
                                        }
                                        approve::Prompt::Ask { question, options } => {
                                            let body = approve::ask_prompt_text(&question, &options);
                                            c4.respond(&t4, &ctx4, &body).await
                                        }
                                        approve::Prompt::AskMulti { question, options } => {
                                            let txt = approve::multi_prompt_text(&question, &options);
                                            c4.respond(&t4, &ctx4, &txt).await
                                        }
                                    };
                                    if let Err(e) = r {
                                        tracing::error!("微信审批提示发送失败: {e}");
                                    }
                                }
                            });
                        }
                        let approver = approve::Approver { session: session.clone(), pending: pend3, notify: ntx };
                        let agent = agents::Agent { cfg: &cfg3, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: false, observer: None, approve: Some(&approver) };
                        let user_text = crate::skills::expand_slash_skill(&cfg3.skills_dir(), inb.content.clone());
                        let mut reply = match agent.run(&session, &user_text).await {
                            Ok(r) => r,
                            Err(e) => format!("出错: {e}"),
                        };
                        reply = apply_goal_markers(&store, &session, reply);
                        // 收尾时若还有中途补充（恰在 agent 收尾后到达），仍持锁继续跑，避免丢失
                        while let Some(extra) = steer::take(&session) {
                            tracing::info!(%session, "收尾时消费中途补充[微信]: {}", extra.chars().take(60).collect::<String>());
                            let r2 = match agent.run(&session, &format!("[用户中途补充] {extra}")).await {
                                Ok(r) => r,
                                Err(e) => format!("出错: {e}"),
                            };
                            if !reply.is_empty() {
                                reply.push('\n');
                            }
                            reply.push_str(&r2);
                        }
                        let (text, mut media) = split_media(&reply);
                        media.extend(outbox.into_inner().unwrap());
                        if !text.is_empty() {
                            if let Err(e) = c3.respond(&inb.target, &inb.context_token, &text).await {
                                tracing::error!("微信回复失败: {e}");
                            }
                        }
                        for p in media {
                            if let Err(e) = c3.send_media(&inb.target, &inb.context_token, &p).await {
                                tracing::error!("微信发附件 {p}: {e}");
                                let _ = c3.respond(&inb.target, &inb.context_token, &format!("[附件发送失败: {p} — {e}]")).await;
                            }
                        }
                        // 用户刚发言 → context_token 新鲜，补发离线期间没送达的通知（会话窗口外主动推送被拒的）
                        let _flushed = c3.flush_pending(&inb.target, &inb.context_token).await;
                        // terminal background 任务完成 → 主动推送到会话
                        for j in bg_jobs.into_inner().unwrap() {
                            let c5 = c3.clone();
                            let t5 = inb.target.clone();
                            let cfg5 = cfg3.clone();
                            let ex5 = exec3.clone();
                            tokio::spawn(async move { watch_bg_job_weixin(&c5, &t5, j, &cfg5, &ex5).await; });
                        }
                        // 后台子代理还没跑完 → 起 watcher，完成后发回会话
                        if subagents::running(&session) > 0 {
                            let c6 = c3.clone();
                            let t6 = inb.target.clone();
                            let s6 = session.clone();
                            let cfg6 = cfg3.clone();
                            let ex6 = exec3.clone();
                            tokio::spawn(async move {
                                watch_subagents_weixin(&c6, &t6, &s6, &cfg6, &ex6).await;
                            });
                        }
                        // agent 回合里跑过 `lyzbot update`：回复已发出，现在重启服务生效
                        maybe_restart_after_turn("weixin").await;
                    });
                    exec_rx.register(&reg_session, tid, jh.abort_handle());
                }
            });

            // cron tick：本进程只跑 target 以 weixin: 开头的任务
            {
                let cfgc = cfg.clone();
                let c = client.clone();
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(20));
                    loop {
                        tick.tick().await;
                        if let Err(e) = run_cron_weixin(&cfgc, &c).await {
                            tracing::error!("cron: {e:#}");
                        }
                        if let Err(e) = run_cron_local(&cfgc).await {
                            tracing::error!("cron local: {e:#}");
                        }
                    }
                });
            }

            client.run(tx).await?;
        }
    }
    Ok(())
}

/// /compress 命令：强制压缩本会话历史为摘要
async fn compress_command(cfg: &Arc<config::Config>, session: &str) -> String {
    let store = match store::Store::open(&cfg.db_path()) {
        Ok(s) => s,
        Err(e) => return format!("/compress 失败: {e}"),
    };
    let reg = match tools::ToolRegistry::discover(&cfg.tools_dir()) {
        Ok(r) => r,
        Err(e) => return format!("/compress 失败: {e}"),
    };
    let outbox = std::sync::Mutex::new(Vec::new());
    let bg_jobs = std::sync::Mutex::new(Vec::new());
    let agent = agents::Agent { cfg, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: false, observer: None, approve: None };
    match agent.maybe_compact(session, true).await {
        Ok(Some(info)) => format!("✅ {info}（原文已存档，摘要已生效）"),
        Ok(None) => "没有可压缩的历史（消息太少或摘要为空）".to_string(),
        Err(e) => format!("/compress 失败: {e}"),
    }
}

/// /model 命令：查看/切换模型或供应商
/// - `/model <供应商名>`：写 model_override.json（整端点切换：api_base/api_key/model…）
/// - `/model <模型名>`：只在当前端点换模型名（有 json 覆盖则改 json，否则写 model_override.txt）
/// - `/model reset`：删两个覆盖文件，回 config 默认
fn model_command(content: &str, cfg: &config::Config) -> Option<String> {
    model_command_in(&config::data_dir(), content, cfg)
}

/// 同 model_command，data_dir 可注（单测用）
pub(crate) fn model_command_in(base: &std::path::Path, content: &str, cfg: &config::Config) -> Option<String> {
    let t = content.trim();
    let lower = t.to_ascii_lowercase();
    if !(lower == "/model" || lower.starts_with("/model ")) {
        return None;
    }
    let txt_path = base.join("model_override.txt");
    let json_path = base.join("model_override.json");
    let cur = {
        // 与 model::effective_model 相同优先级，但读的是 base（便于单测注入）
        if let Some(o) = std::fs::read_to_string(json_path.clone()).ok().and_then(|s| serde_json::from_str::<crate::model::ModelOverride>(&s).ok()) {
            if !o.model.trim().is_empty() { o.model } else { cfg.model.model.clone() }
        } else if let Ok(s) = std::fs::read_to_string(&txt_path) {
            let t = s.trim();
            if t.is_empty() { cfg.model.model.clone() } else { t.to_string() }
        } else {
            cfg.model.model.clone()
        }
    };
    let cur_src = if json_path.exists() {
        "供应商切换"
    } else if txt_path.exists() {
        "模型名切换"
    } else {
        "config 默认"
    };
    let provs: Vec<&config::ModelCfg> = cfg
        .model
        .providers
        .iter()
        .filter(|p| p.name.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false))
        .collect();
    let arg = t[6..].trim();
    if arg.is_empty() {
        let mut s = format!(
            "当前模型: {cur}（{cur_src}；config 默认: {} @ {}）\n用法: /model <供应商名|模型名> 切换，/model reset 恢复默认",
            cfg.model.model, cfg.model.api_base
        );
        if !provs.is_empty() {
            s.push_str(&format!("\n可用供应商（{} 个）:", provs.len()));
            for p in &provs {
                s.push_str(&format!(
                    "\n- {}：{} @ {}",
                    p.name.as_deref().unwrap_or(""),
                    p.model,
                    p.api_base
                ));
            }
        }
        return Some(s);
    }
    if arg == "reset" {
        let _ = std::fs::remove_file(&txt_path);
        let _ = std::fs::remove_file(&json_path);
        return Some(format!(
            "已恢复默认模型: {} @ {}",
            cfg.model.model, cfg.model.api_base
        ));
    }
    // 1) 供应商名 → 整端点切换
    if let Some(p) = provs
        .iter()
        .find(|p| p.name.as_deref().map(|n| n.trim().eq_ignore_ascii_case(arg)).unwrap_or(false))
    {
        let o = crate::model::ModelOverride {
            api_base: p.api_base.clone(),
            api_key: p.api_key.clone(),
            model: p.model.clone(),
            reasoning_effort: p.reasoning_effort.clone(),
            web_tools: p.web_tools,
            tier: p.tier.clone(),
        };
        return Some(match serde_json::to_string_pretty(&o)
            .map_err(|e| e.to_string())
            .and_then(|js| std::fs::write(&json_path, js).map_err(|e| e.to_string()))
        {
            Ok(_) => {
                let _ = std::fs::remove_file(&txt_path);
                format!(
                    "已切换到供应商「{}」: {} @ {}（后续对话生效；/model reset 可恢复）",
                    p.name.as_deref().unwrap_or(""),
                    p.model,
                    p.api_base
                )
            }
            Err(e) => format!("写入失败: {e}"),
        });
    }
    // 2) 只换模型名：沿用当前生效端点（有供应商覆盖就改 json 的 model 字段）
    if let Some(mut o) = std::fs::read_to_string(&json_path)
        .ok()
        .and_then(|s| serde_json::from_str::<crate::model::ModelOverride>(&s).ok())
    {
        o.model = arg.to_string();
        return Some(match serde_json::to_string_pretty(&o)
            .map_err(|e| e.to_string())
            .and_then(|js| std::fs::write(&json_path, js).map_err(|e| e.to_string()))
        {
            Ok(_) => format!(
                "已切换模型为: {arg}（沿用当前供应商端点 {}；/model reset 可恢复）",
                o.api_base
            ),
            Err(e) => format!("写入失败: {e}"),
        });
    }
    Some(match std::fs::write(&txt_path, arg) {
        Ok(_) => format!("已切换模型为: {arg}（沿用当前端点 {}；/model reset 可恢复）", cfg.model.api_base),
        Err(e) => format!("写入失败: {e}"),
    })
}

/// 重启恢复：把持久化子代理（本通道前缀）恢复进注册表——
/// state=running → 重新 spawn 续跑（沿用原 id）；已结束（done/failed/stopped）→ 回填终态，等 followup 送达。
/// 返回涉及的 session（去重），调用方为每个 session 起一个 followup watcher。
fn restore_subagents(cfg: &Arc<config::Config>, prefix: &str) -> Vec<String> {
    let mut sessions: Vec<String> = Vec::new();
    let Ok(st) = store::Store::open(&cfg.db_path()) else {
        return sessions;
    };
    let Ok(rows) = st.sub_rows_prefix(prefix) else {
        return sessions;
    };
    for r in rows {
        let schema: Option<serde_json::Value> = if r.schema.trim().is_empty() {
            None
        } else {
            serde_json::from_str(&r.schema).ok()
        };
        if r.state == "running" {
            subagents::register_with_id(&r.id, &r.session, &r.goal);
            let h = agents::spawn_subagent_task(
                (**cfg).clone(),
                r.id.clone(),
                r.goal.clone(),
                r.context.clone(),
                schema,
                None,
            );
            subagents::set_abort(&r.id, h.abort_handle());
            tracing::info!("重启恢复：子代理 {} 续跑「{}」", r.id, r.goal);
        } else {
            subagents::restore_finished(&r.id, &r.session, &r.goal, &r.state, &r.result);
            tracing::info!("重启恢复：子代理 {} 结果待补送（{}）", r.id, r.state);
        }
        if !sessions.contains(&r.session) {
            sessions.push(r.session);
        }
    }
    if !sessions.is_empty() {
        tracing::info!("重启恢复：{} 个会话有持久化子代理", sessions.len());
    }
    sessions
}

fn respawn_subagents_qq(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::qq::QqClient>,
    exec: &Arc<exec::SessionExec>,
) {
    for session in restore_subagents(cfg, "qq:") {
        let Some(target) = channel::qq::Target::parse(&session) else {
            continue;
        };
        let c = client.clone();
        let cfg2 = cfg.clone();
        let ex = exec.clone();
        let s = session.clone();
        tokio::spawn(async move { watch_subagents_qq(&c, &target, &s, &cfg2, &ex).await });
    }
}

fn respawn_subagents_wecom(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::wecom::WecomClient>,
    exec: &Arc<exec::SessionExec>,
) {
    for session in restore_subagents(cfg, "wecom:") {
        let Some(target) = channel::wecom::Target::parse(&session) else {
            continue;
        };
        let c = client.clone();
        let cfg2 = cfg.clone();
        let ex = exec.clone();
        let s = session.clone();
        tokio::spawn(async move { watch_subagents_wecom(&c, &target, &s, &cfg2, &ex).await });
    }
}

fn respawn_subagents_weixin(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::weixin::WeixinClient>,
    exec: &Arc<exec::SessionExec>,
) {
    for session in restore_subagents(cfg, "weixin:") {
        let Some(target) = channel::weixin::Target::parse(&session) else {
            continue;
        };
        let c = client.clone();
        let cfg2 = cfg.clone();
        let ex = exec.clone();
        let s = session.clone();
        tokio::spawn(async move { watch_subagents_weixin(&c, &target, &s, &cfg2, &ex).await });
    }
}

/// 轮询后台任务退出码文件，出现后把结果推送到 QQ 会话（最长约 4 小时）
/// 重启恢复：把上轮未完成的后台任务重新挂上 watcher（rc 已存在则立刻补发通知）
fn respawn_bg_watchers_qq(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::qq::QqClient>,
    exec: &Arc<exec::SessionExec>,
) {
    let Ok(st) = store::Store::open(&cfg.db_path()) else {
        return;
    };
    let Ok(rows) = st.bg_list_prefix("qq:") else { return };
    if rows.is_empty() {
        return;
    }
    tracing::info!("重启恢复：{} 个未完成后台任务重新挂 watcher", rows.len());
    for r in rows {
        let Some(target) = channel::qq::Target::parse(&r.session) else {
            let _ = st.bg_remove(r.id);
            continue;
        };
        let job = crate::agents::BgJob {
            id: r.id,
            pid: r.pid,
            cmd: r.cmd,
            log: r.log,
            rc: r.rc,
            created_at: r.created_at,
        };
        let c = client.clone();
        let cfgc = cfg.clone();
        let ex = exec.clone();
        tokio::spawn(async move {
            watch_bg_job_qq(&c, &target, job, &cfgc, &ex).await;
        });
    }
}

/// 同上，企微
fn respawn_bg_watchers_wecom(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::wecom::WecomClient>,
    exec: &Arc<exec::SessionExec>,
) {
    let Ok(st) = store::Store::open(&cfg.db_path()) else {
        return;
    };
    let Ok(rows) = st.bg_list_prefix("wecom:") else { return };
    if rows.is_empty() {
        return;
    }
    tracing::info!("重启恢复：{} 个未完成后台任务重新挂 watcher(企微)", rows.len());
    for r in rows {
        let Some(target) = channel::wecom::Target::parse(&r.session) else {
            let _ = st.bg_remove(r.id);
            continue;
        };
        let job = crate::agents::BgJob {
            id: r.id,
            pid: r.pid,
            cmd: r.cmd,
            log: r.log,
            rc: r.rc,
            created_at: r.created_at,
        };
        let c = client.clone();
        let cfgc = cfg.clone();
        let ex = exec.clone();
        tokio::spawn(async move {
            watch_bg_job_wecom(&c, &target, job, &cfgc, &ex).await;
        });
    }
}

/// 后台任务结束是否成功（unit 型看 Result=success；普通型看 rc 文件内容 == "0"）
fn bg_looks_ok(rc: &str) -> bool {
    let r = rc.trim();
    r.contains("Result=success") || r == "0"
}

/// 后台任务结束通知的模板文本（模型汇报回合不可用时的兜底；成功/失败分标题）
fn bg_notice_text(job: &agents::BgJob, rc: &str, tail: &str) -> String {
    let head = if bg_looks_ok(rc) { "🔔 后台任务完成" } else { "❌ 后台任务失败" };
    format!("{head}：{}\n退出码/状态 {}\n最近输出:\n{}", job.cmd, rc, tail)
}

/// 后台任务结束后起一个 agent 回合向用户正经汇报（成功给结论；失败查日志说原因+下一步）。
/// 拿不到会话锁（正在跑别的回合，最多等 90s）/ 出错 → None（调用方退回模板通知）。
async fn bg_followup(
    session: &str,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
    job: &agents::BgJob,
    rc: &str,
    tail: &str,
) -> Option<String> {
    let slock = exec.lock_for(session);
    let _g = tokio::time::timeout(std::time::Duration::from_secs(90), slock.lock())
        .await
        .ok()?;
    let store = store::Store::open(&cfg.db_path()).ok()?;
    let reg = tools::ToolRegistry::discover(&cfg.tools_dir()).ok()?;
    let outbox = std::sync::Mutex::new(Vec::new());
    let bg_jobs = std::sync::Mutex::new(Vec::new());
    let agent = agents::Agent { cfg, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: false, observer: None, approve: None };
    let notice = bg_notice_text(job, rc, tail);
    let prompt = if bg_looks_ok(rc) {
        format!("{notice}\n\n（后台任务刚结束，成功。请向用户简洁汇报结论：做了什么、关键数字；可疑的话可看日志核实）")
    } else {
        format!("{notice}\n\n（后台任务刚结束，失败了。请先查明原因（可读日志/跑只读命令），再用几句话告诉用户：失败原因 + 现在该怎么办/下一步建议）")
    };
    match agent.run(session, &prompt).await {
        Ok(r) if !r.trim().is_empty() => Some(r),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(%session, "后台任务汇报回合出错: {e}");
            None
        }
    }
}

async fn watch_bg_job_qq(
    client: &Arc<channel::qq::QqClient>,
    target: &channel::qq::Target,
    job: agents::BgJob,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
) {
    let store = store::Store::open(&cfg.db_path()).ok();
    let deadline = job.created_at + if job.rc.starts_with("unit:") { 24 * 3600 } else { 4 * 3600 }; // unit 型 24h，普通 4h
    let mut i = 0u32;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        i += 1;
        if let Some((rc, tail)) = bg_done_result(&job) {
            let sess = target.session_key();
            let msg = match bg_followup(&sess, cfg, exec, &job, &rc, &tail).await {
                Some(r) => r,
                None => bg_notice_text(&job, &rc, &tail),
            };
            if let Err(e) = client.send(target, "", &msg).await {
                tracing::error!("后台任务通知发送失败: {e}");
            }
            if job.id > 0 {
                if let Some(st) = &store {
                    let _ = st.bg_remove(job.id);
                }
            }
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if now >= deadline {
            tracing::warn!("后台任务 4h 未完成，停止追踪: {}", job.cmd);
            if job.id > 0 {
                if let Some(st) = &store {
                    let _ = st.bg_remove(job.id);
                }
            }
            return;
        }
        // 每隔 10s 看登记还在不在（bg_manage kill / 被清理 → 退出）
        if job.id > 0 && i % 5 == 0 {
            if let Some(st) = &store {
                if let Ok(None) = st.bg_get(job.id) {
                    return;
                }
            }
        }
    }
}

/// 同上，企微通道（主动消息）
async fn watch_bg_job_wecom(
    client: &Arc<channel::wecom::WecomClient>,
    target: &channel::wecom::Target,
    job: agents::BgJob,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
) {
    let store = store::Store::open(&cfg.db_path()).ok();
    let deadline = job.created_at + if job.rc.starts_with("unit:") { 24 * 3600 } else { 4 * 3600 };
    let mut i = 0u32;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        i += 1;
        if let Some((rc, tail)) = bg_done_result(&job) {
            let sess = target.session_key();
            let msg = match bg_followup(&sess, cfg, exec, &job, &rc, &tail).await {
                Some(r) => r,
                None => bg_notice_text(&job, &rc, &tail),
            };
            if let Err(e) = client.send_proactive(target, &msg).await {
                tracing::error!("企微后台任务通知失败: {e}");
            }
            if job.id > 0 {
                if let Some(st) = &store {
                    let _ = st.bg_remove(job.id);
                }
            }
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if now >= deadline {
            tracing::warn!("后台任务 4h 未完成，停止追踪(企微): {}", job.cmd);
            if job.id > 0 {
                if let Some(st) = &store {
                    let _ = st.bg_remove(job.id);
                }
            }
            return;
        }
        if job.id > 0 && i % 5 == 0 {
            if let Some(st) = &store {
                if let Ok(None) = st.bg_get(job.id) {
                    return;
                }
            }
        }
    }
}

/// 后台子代理 watcher（QQ）：等本会话有子代理结束 → 拿会话锁起一轮 agent 整合结果并推送（最长 1 小时）
async fn watch_subagents_qq(
    client: &Arc<channel::qq::QqClient>,
    target: &channel::qq::Target,
    session: &str,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
) {
    for _ in 0..1800 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Some(reply) = run_subagent_followup(session, cfg, exec).await {
            if let Err(e) = client.send(target, "", &reply).await {
                tracing::error!("子代理结果推送失败: {e}");
            }
            if subagents::running(session) == 0 {
                return;
            }
        }
    }
}

/// 同上，企微通道（主动消息）
async fn watch_subagents_wecom(
    client: &Arc<channel::wecom::WecomClient>,
    target: &channel::wecom::Target,
    session: &str,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
) {
    for _ in 0..1800 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Some(reply) = run_subagent_followup(session, cfg, exec).await {
            if let Err(e) = client.send_proactive(target, &reply).await {
                tracing::error!("企微子代理结果推送失败: {e}");
            }
            if subagents::running(session) == 0 {
                return;
            }
        }
    }
}

/// 若本会话有已完成的子代理，拿会话锁跑一轮 agent 把结果整合成回复，返回回复文本（没有则 None）
async fn run_subagent_followup(
    session: &str,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
) -> Option<String> {
    let finished = subagents::take_finished(session);
    if finished.is_empty() {
        return None;
    }
    let txt = finished
        .iter()
        .map(|(id, goal, out)| format!("[子代理 {id} 完成] 任务「{goal}」\n结果: {}", out.trim()))
        .collect::<Vec<_>>()
        .join("\n\n");
    let prompt = format!("{txt}\n\n（后台子代理刚完成，请整合结果向用户简洁汇报）");
    let slock = exec.lock_for(session);
    let _sl = slock.lock().await;
    let store = match store::Store::open(&cfg.db_path()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("store: {e}");
            return None;
        }
    };
    let reg = match tools::ToolRegistry::discover(&cfg.tools_dir()) {
        Ok(r) => r,
        Err(e) => {
            tracing::error!("tools: {e}");
            return None;
        }
    };
    let outbox = std::sync::Mutex::new(Vec::new());
    let bg_jobs = std::sync::Mutex::new(Vec::new());
    let agent = agents::Agent { cfg, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: false, observer: None, approve: None };
    match agent.run(session, &prompt).await {
        Ok(r) => {
            // 结果已整合送达 → 删持久化子代理行（防止重启后重复补送）
            for (id, _, _) in &finished {
                let _ = store.sub_remove(id);
            }
            Some(r)
        }
        Err(e) => Some(format!("后台子代理完成，但整合回复出错: {e}\n{txt}")),
    }
}

/// 取文件末尾 max_chars 个字符
/// 后台任务是否完成：普通任务看 rc 文件；systemd unit 型（rc 形如 "unit:<name>"）轮询 is-active。
/// 完成返回 (状态串, 输出尾巴)；未完成/不可用返回 None
fn bg_done_result(job: &agents::BgJob) -> Option<(String, String)> {
    if let Some(unit) = job.rc.strip_prefix("unit:") {
        let out = std::process::Command::new("systemctl")
            .args(["--user", "is-active", unit])
            .output()
            .ok()?;
        let state = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if state.is_empty() || matches!(state.as_str(), "active" | "activating" | "reloading" | "deactivating") {
            return None; // 还在跑 / systemctl 不可用
        }
        let res = std::process::Command::new("systemctl")
            .args(["--user", "show", "-p", "Result", "--value", unit])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let j = std::process::Command::new("journalctl")
            .args(["--user", "-u", unit, "-n", "15", "-o", "cat"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        let tail: String = j.chars().rev().take(800).collect::<Vec<_>>().into_iter().rev().collect();
        let res_s = if res.is_empty() { "-".to_string() } else { res };
        return Some((format!("{state}（Result={res_s}）"), tail));
    }
    std::fs::read_to_string(&job.rc)
        .ok()
        .map(|rc| (rc.trim().to_string(), tail_file(&job.log, 1500)))
}

fn tail_file(path: &str, max_chars: usize) -> String {
    match std::fs::read_to_string(path) {
        Ok(s) => {
            let cs: Vec<char> = s.chars().collect();
            let start = cs.len().saturating_sub(max_chars);
            let t: String = cs[start..].iter().collect();
            let t = t.trim().to_string();
            if t.is_empty() { "（无输出）".to_string() } else { t }
        }
        Err(_) => "（读不到日志文件）".to_string(),
    }
}

/// QQ 语音入站：内容含「[用户发送了语音…已保存到: <path>]」时，调本地 ASR 脚本转写，
/// 成功则把内容替换成 [用户语音转写] 文本；失败保持原文（模型仍可用 voice_asr 工具再试）。
async fn maybe_transcribe_voice(content: &str) -> String {
    if !content.contains("[用户发送了语音") {
        return content.to_string();
    }
    let marker = "已保存到: ";
    let Some(pos) = content.find(marker) else {
        return content.to_string();
    };
    let rest = &content[pos + marker.len()..];
    let end = rest
        .find(|c: char| c == ']' || c == '\n' || c == ' ')
        .unwrap_or(rest.len());
    let path = rest[..end].trim();
    if path.is_empty() {
        return content.to_string();
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let out = tokio::process::Command::new(format!("{home}/lyzbot/.venv-asr/bin/python"))
        .arg(format!("{home}/lyzbot/tools/voice_asr.py"))
        .arg(path)
        .output()
        .await;
    match out {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if text.is_empty() {
                return content.to_string();
            }
            tracing::info!("QQ 语音转写: {text}");
            format!("[用户语音转写] {text}\n（原语音文件: {path}）")
        }
        Ok(o) => {
            let err: String = String::from_utf8_lossy(&o.stderr).chars().take(200).collect();
            tracing::warn!("语音转写失败: {err}");
            content.to_string()
        }
        Err(e) => {
            tracing::warn!("语音转写脚本启动失败: {e}");
            content.to_string()
        }
    }
}

/// 写重启通知文件并用 systemd-run 起独立临时 unit 延迟重启（避免服务于重启时把自己杀掉）
fn trigger_self_restart(target: &str) -> Result<()> {
    let dir = config::data_dir();
    let _ = std::fs::create_dir_all(&dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let p = dir.join("restart_notify.json");
    // 防重放：30 秒内已有一次重启通知（/restart 消息被重投/回放）→ 忽略，不重复重启
    if let Ok(old) = std::fs::read_to_string(&p) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&old) {
            let pts = v["ts"].as_u64().unwrap_or(0);
            if ts.saturating_sub(pts) < 30 {
                tracing::warn!(%target, "30 秒内已有重启通知（ts={pts}），忽略重复 /restart");
                return Ok(());
            }
        }
    }
    std::fs::write(&p, serde_json::json!({"target": target, "ts": ts}).to_string())?;
    // 1) Linux 优先 systemd-run 临时 unit（不依赖 supervise 监督器）
    #[cfg(target_os = "linux")]
    {
        let unit = format!("lyzbot-selfrestart-{ts}");
        let script = "sleep 2; systemctl --user try-restart lyzbot.service lyzbot-wecom.service lyzbot-weixin.service";
        let out = std::process::Command::new("systemd-run")
            .args(["--user", "--collect", "--no-block", &format!("--unit={unit}"), "bash", "-c", script])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                tracing::info!(%target, "已触发重启（unit {unit}）");
                return Ok(());
            }
            Ok(o) => tracing::warn!(
                %target,
                "systemd-run 失败（{}），改走 supervise/launchd 通道",
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => tracing::warn!(%target, "systemd-run 不可用（{e}），改走 supervise/launchd 通道"),
        }
    }
    // 2) 通用（Windows 必走这里；macOS / 无 systemd-run 的 Linux 兜底）：
    //    延迟 2 秒后走 update::trigger_restart_all（supervise 控制文件 / launchd / 已装 systemd unit）。
    //    先同步探活，没可重启对象就直说，不谎报「正在重启」。
    let base = config::home_dir_default();
    let has_supervise = crate::supervise::supervisor_alive(&base);
    #[cfg(target_os = "macos")]
    let has_launchd = crate::service::installed_agents().iter().any(|(_, _, running, _)| *running);
    #[cfg(not(target_os = "macos"))]
    let has_launchd = false;
    if !has_supervise && !has_launchd {
        #[cfg(target_os = "linux")]
        anyhow::bail!("systemd-run 不可用，且未发现运行中的 `lyzbot supervise` 监督器（无 systemd 环境请用 `lyzbot supervise start` 常驻）");
        #[cfg(target_os = "macos")]
        anyhow::bail!("没有正在运行的 lyzbot LaunchAgent 或 `lyzbot supervise` 监督器，无法自动重启");
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        anyhow::bail!("未发现运行中的 `lyzbot supervise` 监督器：升级已装好但无法自动重启。请用任务计划/启动项常驻 `lyzbot supervise`，或手动重启（参考 scripts/upgrade-windows.ps1）");
    }
    let tg = target.to_string();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        match crate::update::trigger_restart_all() {
            Ok(u) => tracing::info!(%tg, "已触发重启: {}", u.join(" ")),
            Err(e) => tracing::warn!(%tg, "升级后触发重启失败: {e}"),
        }
    });
    Ok(())
}

/// /update 命令处理结果（三通道共用）
enum UpdateCmdReply {
    NotCmd,
    Text(String),
    TextThenRestart(String),
}

/// 处理 `/update`（=立即升级）/ `/update check`（只查）/ `/升级` / `/更新检查`；非 update 命令返回 NotCmd。
/// 异步：下载/校验都在这里做；成功安装后由调用方发回复再 trigger_self_restart。
async fn maybe_handle_update_cmd(cfg: &config::Config, text: &str) -> UpdateCmdReply {
    let t = text.trim();
    let low = t.to_ascii_lowercase();
    let is_check = low == "/update check" || t == "/更新检查";
    let is_cmd = is_check || low == "/update" || t == "/升级" || t == "/更新";
    if !is_cmd {
        return UpdateCmdReply::NotCmd;
    }
    let base = config::home_dir_default();
    if is_check {
        return match update::run_check(&base, true).await {
            Ok(o) => UpdateCmdReply::Text(format!(
                "当前 {} → 最新 {}{}",
                o.current,
                o.latest,
                if o.newer { "，回复 /update 升级" } else { "（已是最新）" }
            )),
            Err(e) => UpdateCmdReply::Text(format!("检查失败: {e}")),
        };
    }
    let rel = match update::fetch_latest().await {
        Ok(r) => r,
        Err(e) => return UpdateCmdReply::Text(format!("升级失败（查最新版本失败）: {e}")),
    };
    if !update::is_newer(&rel.version, update::current_version()) {
        return UpdateCmdReply::Text(format!(
            "已是最新 {}（GitHub 最新 {}）",
            update::current_version(),
            rel.version
        ));
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => return UpdateCmdReply::Text(format!("升级失败（取当前路径失败）: {e}")),
    };
    match update::apply_release(cfg, &rel, &exe, &base).await {
        Ok(msg) => UpdateCmdReply::TextThenRestart(format!("✅ {msg}\n♻️ 约 2 秒后重启服务生效。")),
        Err(e) => UpdateCmdReply::Text(format!("升级失败: {e}")),
    }
}

/// 本轮回复已发出：若 agent 回合里跑过 `lyzbot update`（写过 .restart_pending）→ 稍等回复送达后重启服务生效
async fn maybe_restart_after_turn(tag: &str) {
    if !update::take_restart_after_turn(&config::home_dir_default()) {
        return;
    }
    tracing::info!(%tag, "回合后重启：agent 回合内升级过，回复已发出，触发服务重启");
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    match update::trigger_restart_all() {
        Ok(u) => tracing::info!("回合后重启已触发: {}", u.join(" ")),
        Err(e) => tracing::warn!("回合后重启失败: {e}"),
    }
}

/// 取走重启通知文件（只取自己通道前缀的；别的通道的不动）
fn take_restart_notify(prefix: &str) -> Option<String> {
    let p = config::data_dir().join("restart_notify.json");
    let s = std::fs::read_to_string(&p).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    let t = v["target"].as_str()?.to_string();
    if !t.starts_with(prefix) {
        return None;
    }
    let _ = std::fs::remove_file(&p);
    Some(t)
}

/// 把一次 local cron 的结果追加写到 <dir>/<id>.md（带时间戳小标题）
fn append_cron_local_output(
    dir: &std::path::Path,
    id: i64,
    cron_expr: &str,
    text: &str,
) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("{id}.md"));
    let stamp = {
        let (mi, hr, dom, mon, _) = cron::local_now();
        format!("{mon:02}-{dom:02} {hr:02}:{mi:02}")
    };
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path)?;
    writeln!(f, "\n## {stamp} ({cron_expr})\n{text}")?;
    Ok(path)
}

/// local 任务的 cron tick：跑 target == "local" 的任务，结果追加写到 <data_dir>/cron/output/<id>.md
async fn run_cron_local(cfg: &Arc<config::Config>) -> Result<()> {
    if config::is_paused() {
        return Ok(()); // 暂停态：cron dispatch 停止（`lyzbot resume` 恢复）
    }
    let store = store::Store::open(&cfg.db_path())?;
    let mk = cron::minute_key();
    for (row, due) in store.cron_due(mk, "local")? {
        if row.target != "local" {
            continue;
        }
        store.cron_mark_run(row.id, mk)?;
        tracing::info!("cron [{}] 触发（local）", row.id);
        let cfg2 = cfg.clone();
        tokio::spawn(async move {
            let mut result = exec_cron_job(&cfg2, &row, due).await;
            if result.0.starts_with("出错:") {
                tracing::warn!("cron [{}] 执行失败，10s 后重试: {}", row.id, result.0);
                incidents::record_cron_fail(&config::home_dir_default(), row.id, &format!("{}", result.0));
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                result = exec_cron_job(&cfg2, &row, due).await;
            }
            let (text, media) = result;
            let mut text = text;
            if !media.is_empty() {
                text.push_str("\n\n[附件路径]");
                for m in &media {
                    text.push_str(&format!("\n- {m}"));
                }
            }
            let dir = config::data_dir().join("cron").join("output");
            match append_cron_local_output(&dir, row.id, &row.cron, &text) {
                Ok(path) => tracing::info!("cron [{}] 结果已写 {}", row.id, path.display()),
                Err(e) => tracing::error!("cron [{}] 写输出失败: {e}", row.id),
            }
        });
    }
    Ok(())
}

/// 滞后时长的人类可读描述（用于补跑提示）
fn fmt_lag(mins: i64) -> String {
    if mins >= 1440 {
        format!("{}天{}小时", mins / 1440, (mins % 1440) / 60)
    } else if mins >= 60 {
        format!("{}小时{}分", mins / 60, mins % 60)
    } else {
        format!("{mins}分钟")
    }
}

/// 执行一条 cron 任务：跑 agent，返回（正文, 附件路径列表）
/// due_min = 触发的那次计划命中分钟（准点≈当前分钟；补跑时是过去某次命中）
async fn exec_cron_job(
    cfg: &Arc<config::Config>,
    row: &store::CronRow,
    due_min: i64,
) -> (String, Vec<String>) {
    let session = format!("cron:{}", row.target);
    let store = match store::Store::open(&cfg.db_path()) {
        Ok(s) => s,
        Err(e) => return (format!("出错: 打开数据库失败 {e}"), vec![]),
    };
    let reg = match tools::ToolRegistry::discover(&cfg.tools_dir()) {
        Ok(r) => r,
        Err(e) => return (format!("出错: 加载工具失败 {e}"), vec![]),
    };
    let outbox = std::sync::Mutex::new(Vec::new());
    let bg_jobs = std::sync::Mutex::new(Vec::new());
    let agent = agents::Agent { cfg, store: &store, tools: &reg, outbox: &outbox, bg_jobs: &bg_jobs, selfheal: row.selfheal, observer: None, approve: None };
    // 可选脚本：<data_dir>/scripts/<name>（相对名，拒 .. / 绝对路径）。先跑脚本，stdout 拼进 prompt
    let mut script_out = String::new();
    if !row.script.trim().is_empty() {
        let name = row.script.trim();
        if name.contains("..") || name.starts_with('/') || std::path::Path::new(name).is_absolute() {
            script_out = "（script 名非法，需为 scripts/ 下相对名，已忽略）".to_string();
        } else {
            let path = config::data_dir().join("scripts").join(name);
            if !path.is_file() {
                script_out = format!("（脚本不存在: {}）", path.display());
            } else {
            match agents::script_prog(&path) {
                None => {
                    // Windows 上 .sh 不可用：跳过并提示，不再跑一个必然失败的占位命令
                    script_out = "（.sh 脚本在 Windows 不支持，请改写为 .py 或 .ps1，已跳过）".to_string();
                }
                Some((interp, args)) => {
                    let mut cmd = std::process::Command::new(interp);
                    cmd.args(args);
                    cmd.env("PYTHONUTF8", "1").env("PYTHONIOENCODING", "utf-8");
                    match cmd.output() {
                        Ok(o) => {
                            let so = String::from_utf8_lossy(&o.stdout).trim().to_string();
                            let se = String::from_utf8_lossy(&o.stderr).trim().to_string();
                            script_out = so.chars().take(8000).collect::<String>();
                            if !o.status.success() {
                                script_out.push_str(&format!(
                                    "\n（脚本退出码 {}，stderr: {}）",
                                    o.status.code().unwrap_or(-1),
                                    se.chars().take(500).collect::<String>()
                                ));
                            }
                        }
                        Err(e) => script_out = format!("（脚本执行失败: {e}）"),
                    }
                }
            }
            }
        }
    }
    let now_min = cron::minute_key();
    let late = now_min - due_min;
    // 补跑（服务当时没在跑，错过原定时间）：加标记，让模型知道这是迟到的补发
    let tag = if late > cron::CATCHUP_LATE_MIN {
        format!(
            "[定时任务补跑 原定 {}（滞后 {}，因服务未运行未准点执行）]",
            cron::format_minute_local(due_min),
            fmt_lag(late)
        )
    } else {
        "[定时任务触发]".to_string()
    };
    let prompt = match (row.prompt.trim().is_empty(), script_out.is_empty()) {
        (true, true) => format!("{tag} （无 prompt 且脚本无输出）"),
        (true, false) => format!("{tag} 下面是定时脚本的输出，请整理后回复用户：\n{script_out}"),
        (false, true) => format!("{tag} {}", row.prompt),
        (false, false) => format!("{tag} {}\n\n[脚本 {} 输出]\n{script_out}", row.prompt, row.script.trim()),
    };
    // 自愈合同后置校验：记录执行前 cron 任务 id 集合，跑完看有没有新建验证任务
    let cron_ids_before: Vec<i64> = store
        .cron_list()
        .map(|v| v.iter().map(|r| r.id).collect())
        .unwrap_or_default();
    let reply = match agent.run(&session, &prompt).await {
        Ok(r) => r,
        Err(e) => format!("出错: {e}"),
    };
    let (mut text, mut media) = split_media(&reply);
    if row.selfheal && text.contains("已自愈") {
        let created = store
            .cron_list()
            .map(|v| v.iter().any(|r| !cron_ids_before.contains(&r.id)))
            .unwrap_or(false);
        if !created {
            text.push_str("\n\n⚠️ [selfheal] 本轮声称已自愈，但未创建验证定时任务（cron_manage add）——修复结果未被自动回查。");
        }
    }
    media.extend(outbox.into_inner().unwrap());
    (text, media)
}

/// QQ 通道的 cron tick：只处理 target 以 qq: 开头的任务
async fn run_cron_qq(cfg: &Arc<config::Config>, client: &Arc<channel::qq::QqClient>) -> Result<()> {
    if config::is_paused() {
        return Ok(()); // 暂停态：cron dispatch 停止（`lyzbot resume` 恢复）
    }
    let store = store::Store::open(&cfg.db_path())?;
    let mk = cron::minute_key();
    for (row, due) in store.cron_due(mk, "qq:")? {
        store.cron_mark_run(row.id, mk)?;
        let target = match channel::qq::Target::parse(&row.target) {
            Some(t) => t,
            None => {
                tracing::warn!("cron [{}] target 无法解析: {}", row.id, row.target);
                continue;
            }
        };
        tracing::info!("cron [{}] 触发 → {}", row.id, row.target);
        let cfg2 = cfg.clone();
        let c = client.clone();
        tokio::spawn(async move {
            // 执行失败（agent/模型错误）→ 10s 后重试一次
            let mut result = exec_cron_job(&cfg2, &row, due).await;
            if result.0.starts_with("出错:") {
                tracing::warn!("cron [{}] 执行失败，10s 后重试: {}", row.id, result.0);
                incidents::record_cron_fail(&config::home_dir_default(), row.id, &format!("{}", result.0));
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                result = exec_cron_job(&cfg2, &row, due).await;
            }
            let (mut text, media) = result;
            if text.starts_with("出错:") {
                text = format!("⚠️ 定时任务 [{}] ({}) 执行失败（已自动重试 1 次）\n{}", row.id, row.cron, text);
            }
            if !text.is_empty() {
                let mut ok = false;
                for attempt in 0..3 {
                    match c.send(&target, "", &text).await {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            tracing::error!("cron 推送失败 [{}]（第 {} 次）: {e}", row.id, attempt + 1);
                            tokio::time::sleep(std::time::Duration::from_secs(3 * (attempt + 1) as u64)).await;
                        }
                    }
                }
                if !ok {
                    tracing::error!("cron [{}] 推送 3 次均失败，结果丢弃", row.id);
                }
            }
            for p in media {
                if let Err(e) = c.send_media(&target, "", &p).await {
                    tracing::error!("cron 附件失败 [{}] {p}: {e}", row.id);
                }
            }
        });
    }
    Ok(())
}

/// 企微通道的 cron tick：只处理 target 以 wecom: 开头的任务
async fn run_cron_wecom(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::wecom::WecomClient>,
) -> Result<()> {
    if config::is_paused() {
        return Ok(()); // 暂停态：cron dispatch 停止（`lyzbot resume` 恢复）
    }
    let store = store::Store::open(&cfg.db_path())?;
    let mk = cron::minute_key();
    for (row, due) in store.cron_due(mk, "wecom:")? {
        store.cron_mark_run(row.id, mk)?;
        let target = match channel::wecom::Target::parse(&row.target) {
            Some(t) => t,
            None => {
                tracing::warn!("cron [{}] target 无法解析: {}", row.id, row.target);
                continue;
            }
        };
        tracing::info!("cron [{}] 触发 → {}", row.id, row.target);
        let cfg2 = cfg.clone();
        let c = client.clone();
        tokio::spawn(async move {
            // 执行失败（agent/模型错误）→ 10s 后重试一次
            let mut result = exec_cron_job(&cfg2, &row, due).await;
            if result.0.starts_with("出错:") {
                tracing::warn!("cron [{}] 执行失败，10s 后重试: {}", row.id, result.0);
                incidents::record_cron_fail(&config::home_dir_default(), row.id, &format!("{}", result.0));
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                result = exec_cron_job(&cfg2, &row, due).await;
            }
            let (mut text, media) = result;
            if text.starts_with("出错:") {
                text = format!("⚠️ 定时任务 [{}] ({}) 执行失败（已自动重试 1 次）\n{}", row.id, row.cron, text);
            }
            if !text.is_empty() {
                let mut ok = false;
                for attempt in 0..3 {
                    match c.send_proactive(&target, &text).await {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            tracing::error!("cron 企微推送失败 [{}]（第 {} 次）: {e}", row.id, attempt + 1);
                            tokio::time::sleep(std::time::Duration::from_secs(3 * (attempt + 1) as u64)).await;
                        }
                    }
                }
                if !ok {
                    tracing::error!("cron [{}] 企微推送 3 次均失败，结果丢弃", row.id);
                }
            }
            for m in &media {
                let mut ok = false;
                for attempt in 0..3 {
                    match c.send_media_proactive(&target, m).await {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            tracing::error!("cron 企微附件推送失败 [{}]（第 {} 次）: {e}", row.id, attempt + 1);
                            tokio::time::sleep(std::time::Duration::from_secs(3 * (attempt + 1) as u64)).await;
                        }
                    }
                }
                if !ok {
                    tracing::error!("cron [{}] 企微附件 3 次均失败: {m}", row.id);
                }
            }
        });
    }
    Ok(())
}

/// 同上，微信（iLink）：重启恢复未完成的后台任务 watcher
fn respawn_bg_watchers_weixin(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::weixin::WeixinClient>,
    exec: &Arc<exec::SessionExec>,
) {
    let Ok(st) = store::Store::open(&cfg.db_path()) else {
        return;
    };
    let Ok(rows) = st.bg_list_prefix("weixin:") else { return };
    if rows.is_empty() {
        return;
    }
    tracing::info!("重启恢复：{} 个未完成后台任务重新挂 watcher(微信)", rows.len());
    for r in rows {
        let Some(target) = channel::weixin::Target::parse(&r.session) else {
            let _ = st.bg_remove(r.id);
            continue;
        };
        let job = crate::agents::BgJob {
            id: r.id,
            pid: r.pid,
            cmd: r.cmd,
            log: r.log,
            rc: r.rc,
            created_at: r.created_at,
        };
        let c = client.clone();
        let cfgc = cfg.clone();
        let ex = exec.clone();
        tokio::spawn(async move {
            watch_bg_job_weixin(&c, &target, job, &cfgc, &ex).await;
        });
    }
}

/// 后台任务 watcher（微信通道，主动消息）
async fn watch_bg_job_weixin(
    client: &Arc<channel::weixin::WeixinClient>,
    target: &channel::weixin::Target,
    job: agents::BgJob,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
) {
    let store = store::Store::open(&cfg.db_path()).ok();
    let deadline = job.created_at + if job.rc.starts_with("unit:") { 24 * 3600 } else { 4 * 3600 };
    let mut i = 0u32;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        i += 1;
        if let Some((rc, tail)) = bg_done_result(&job) {
            let sess = target.session_key();
            let msg = match bg_followup(&sess, cfg, exec, &job, &rc, &tail).await {
                Some(r) => r,
                None => bg_notice_text(&job, &rc, &tail),
            };
            if let Err(e) = client.send_proactive(target, &msg).await {
                tracing::error!("微信后台任务通知失败: {e}");
            }
            if job.id > 0 {
                if let Some(st) = &store {
                    let _ = st.bg_remove(job.id);
                }
            }
            return;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if now >= deadline {
            tracing::warn!("后台任务 4h 未完成，停止追踪(微信): {}", job.cmd);
            if job.id > 0 {
                if let Some(st) = &store {
                    let _ = st.bg_remove(job.id);
                }
            }
            return;
        }
        if job.id > 0 && i % 5 == 0 {
            if let Some(st) = &store {
                if let Ok(None) = st.bg_get(job.id) {
                    return;
                }
            }
        }
    }
}

/// 后台子代理 watcher（微信通道，主动消息）
async fn watch_subagents_weixin(
    client: &Arc<channel::weixin::WeixinClient>,
    target: &channel::weixin::Target,
    session: &str,
    cfg: &Arc<config::Config>,
    exec: &Arc<exec::SessionExec>,
) {
    for _ in 0..1800 {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        if let Some(reply) = run_subagent_followup(session, cfg, exec).await {
            if let Err(e) = client.send_proactive(target, &reply).await {
                tracing::error!("微信子代理结果推送失败: {e}");
            }
            if subagents::running(session) == 0 {
                return;
            }
        }
    }
}

/// 微信通道的 cron tick：只处理 target 以 weixin: 开头的任务
async fn run_cron_weixin(
    cfg: &Arc<config::Config>,
    client: &Arc<channel::weixin::WeixinClient>,
) -> Result<()> {
    if config::is_paused() {
        return Ok(()); // 暂停态：cron dispatch 停止（`lyzbot resume` 恢复）
    }
    let store = store::Store::open(&cfg.db_path())?;
    let mk = cron::minute_key();
    for (row, due) in store.cron_due(mk, "weixin:")? {
        store.cron_mark_run(row.id, mk)?;
        let target = match channel::weixin::Target::parse(&row.target) {
            Some(t) => t,
            None => {
                tracing::warn!("cron [{}] target 无法解析: {}", row.id, row.target);
                continue;
            }
        };
        tracing::info!("cron [{}] 触发 → {}", row.id, row.target);
        let cfg2 = cfg.clone();
        let c = client.clone();
        tokio::spawn(async move {
            let mut result = exec_cron_job(&cfg2, &row, due).await;
            if result.0.starts_with("出错:") {
                tracing::warn!("cron [{}] 执行失败，10s 后重试: {}", row.id, result.0);
                incidents::record_cron_fail(&config::home_dir_default(), row.id, &format!("{}", result.0));
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                result = exec_cron_job(&cfg2, &row, due).await;
            }
            let (mut text, media) = result;
            if text.starts_with("出错:") {
                text = format!("⚠️ 定时任务 [{}] ({}) 执行失败（已自动重试 1 次）\n{}", row.id, row.cron, text);
            }
            if !text.is_empty() {
                let mut ok = false;
                for attempt in 0..3 {
                    match c.send_proactive(&target, &text).await {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            tracing::error!("cron 微信推送失败 [{}]（第 {} 次）: {e}", row.id, attempt + 1);
                            tokio::time::sleep(std::time::Duration::from_secs(3 * (attempt + 1) as u64)).await;
                        }
                    }
                }
                if !ok {
                    tracing::error!("cron [{}] 微信推送 3 次均失败，结果丢弃", row.id);
                }
            }
            for m in &media {
                let mut ok = false;
                for attempt in 0..3 {
                    match c.send_media(&target, "", m).await {
                        Ok(_) => {
                            ok = true;
                            break;
                        }
                        Err(e) => {
                            tracing::error!("cron 微信附件失败 [{}] {m}（第 {} 次）: {e}", row.id, attempt + 1);
                            tokio::time::sleep(std::time::Duration::from_secs(3 * (attempt + 1) as u64)).await;
                        }
                    }
                }
                if !ok {
                    tracing::error!("cron [{}] 微信附件 3 次均失败，丢弃: {m}", row.id);
                }
            }
        });
    }
    Ok(())
}

/// 从回复文本里拆出 `MEDIA:/abs/path` 行（附件），其余为正文
fn split_media(text: &str) -> (String, Vec<String>) {
    let mut kept: Vec<&str> = Vec::new();
    let mut paths = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("MEDIA:") {
            let p = rest.trim();
            // 平台绝对路径都接受（Linux /…；Windows C:\… / C:/…）
            if p.starts_with('/') || std::path::Path::new(p).is_absolute() {
                paths.push(p.to_string());
                continue;
            }
        }
        kept.push(line);
    }
    (kept.join("\n").trim().to_string(), paths)
}

/// doctor 的 Linux 专项体检（非 Linux 直接跳过）：systemd user bus / 已装 unit / linger / journald
fn doctor_linux() {
    if !cfg!(target_os = "linux") {
        return;
    }
    if !std::path::Path::new("/run/systemd/system").exists() {
        println!("⚠️ 没有运行 systemd（容器/精简系统）：`lyzbot service` 不可用，需自行 nohup/supervisor 托管");
        return;
    }
    let units = service::installed_agents();
    if units.is_empty() {
        println!("ℹ️ systemd unit: 未安装（可用 `lyzbot service install --channel qq` 生成并启动）");
    } else {
        for (unit, _p, running, st) in units {
            if running {
                println!("✅ systemd unit {unit}: {st}");
            } else {
                println!("⚠️ systemd unit {unit}: 已安装但未运行（{st}）");
            }
        }
    }
    // 当前进程里能否拿到 user bus（user@<uid>.service 是否活着）
    match std::process::Command::new("systemctl").args(["--user", "show-environment"]).output() {
        Ok(o) if o.status.success() => println!("✅ systemctl --user 可用"),
        Ok(o) => println!(
            "⚠️ systemctl --user 不可用（{}）—— 检查 XDG_RUNTIME_DIR / loginctl enable-linger",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => println!("⚠️ systemctl 不可用: {e}"),
    }
    if let Ok(user) = std::env::var("USER") {
        if let Ok(o) = std::process::Command::new("loginctl").args(["show-user", &user, "-p", "Linger"]).output() {
            if o.status.success() && String::from_utf8_lossy(&o.stdout).contains("Linger=yes") {
                println!("✅ linger 已开启（退出登录后 user unit 仍运行）");
            } else {
                println!("⚠️ linger 未开启：退出登录/ssh 断开后 user manager 停止，unit 随之停（sudo loginctl enable-linger {user}）");
            }
        }
    }
}

/// doctor 的 macOS 专项体检（非 macOS 直接跳过）：LaunchAgent 状态 / 二进制签名 / PATH / 日志目录
fn doctor_macos() {
    if !cfg!(target_os = "macos") {
        return;
    }
    // 1) LaunchAgent
    let agents = service::installed_agents();
    if agents.is_empty() {
        println!("ℹ️ LaunchAgent: 未安装（可用 `lyzbot service install --channel wecom` 生成并启动）");
    } else {
        for (label, _p, running, st) in agents {
            if running {
                println!("✅ LaunchAgent {label}: {st}");
            } else {
                println!("⚠️ LaunchAgent {label}: 已安装但未运行（{st}）");
            }
        }
    }
    // 2) 二进制签名（TCC 按签名身份记权限；ad-hoc 每次重编都变）
    if let Ok(exe) = std::env::current_exe() {
        match std::process::Command::new("codesign").args(["-dv", "--verbose=2"]).arg(&exe).output() {
            Ok(o) if o.status.success() => {
                let txt = String::from_utf8_lossy(&o.stderr);
                let sig = txt
                    .lines()
                    .find(|l| l.starts_with("Signature="))
                    .unwrap_or("已签名");
                let auth = txt.lines().find(|l| l.starts_with("Authority=")).unwrap_or("");
                println!("✅ 二进制签名: {sig} {auth}（{}）", exe.display());
            }
            Ok(_) => println!(
                "⚠️ 二进制未签名（{}）：TCC（完全磁盘访问/自动化/录屏）按签名+路径记权限，未签名或每次重编会反复弹窗（见 INSTALL-macos.md）",
                exe.display()
            ),
            Err(_) => {}
        }
    }
    // 3) PATH 是否含常见 Homebrew / 本地 bin
    let path = std::env::var("PATH").unwrap_or_default();
    for d in ["/opt/homebrew/bin", "/usr/local/bin"] {
        if path.split(':').any(|p| p == d) {
            println!("✅ PATH 含 {d}");
        } else if std::path::Path::new(d).exists() {
            println!("⚠️ 当前 PATH 缺 {d}（launchd 下服务靠 plist 的 PATH，终端里检查 shell 配置）");
        }
    }
    // 4) 日志目录
    let ld = service::logs_dir();
    if ld.exists() {
        println!("ℹ️ 日志目录: {}", ld.display());
    } else {
        println!("ℹ️ 日志目录不存在（安装 service 后自动创建）: {}", ld.display());
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bg_unit_detect_cap_and_done() {
        // detect systemd-run unit
        assert_eq!(
            crate::agents::detect_systemd_unit(r#"{"command":"systemd-run --user --collect --unit=hra019050-proc bash -c x"}"#),
            Some("hra019050-proc".to_string())
        );
        assert_eq!(
            crate::agents::detect_systemd_unit(r#"{"command":"systemd-run --user --unit myjob ls"}"#),
            Some("myjob".to_string())
        );
        assert_eq!(crate::agents::detect_systemd_unit(r#"{"command":"ls -la"}"#), None);
        // 普通 rc 文件型任务：bg_done_result 读文件
        let dir = std::env::temp_dir().join(format!("bgrc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rc = dir.join("x.rc");
        std::fs::write(&rc, "0\n").unwrap();
        let log = dir.join("x.log");
        std::fs::write(&log, "hello-out\n").unwrap();
        let job = crate::agents::BgJob {
            id: 0,
            pid: 1,
            cmd: "sleep 1".into(),
            log: log.to_string_lossy().into(),
            rc: rc.to_string_lossy().into(),
            created_at: 0,
        };
        let (status, tail) = crate::bg_done_result(&job).unwrap();
        assert_eq!(status, "0");
        assert!(tail.contains("hello-out"));
        // unit 型未完成（不存在的 unit → is-active=inactive → 视为已结束不 hang）
        let uj = crate::agents::BgJob { rc: "unit:lyzbot-nope-xyz".into(), ..job.clone() };
        let _ = crate::bg_done_result(&uj); // 不 panic 即可
        let _ = std::fs::remove_dir_all(&dir);
        // cap_tool_output：超长不再丢尾部——全文落盘 + 留路径（学 goose large_response_handler）
        let small = "abc".to_string();
        assert_eq!(crate::agents::cap_tool_output("test:captest", small.clone()), small);
        let big: String = "x".repeat(40_000);
        let capped = crate::agents::cap_tool_output("test:captest", big);
        assert!(capped.chars().count() < 31_000);
        assert!(capped.contains("完整输出已写入"), "应给出落盘路径提示: {capped}");
        // 从提示里取出文件路径，确认全文在盘上、内容完整
        let path = capped
            .split("完整输出已写入 ")
            .nth(1)
            .and_then(|s| s.split('，').next())
            .unwrap_or("")
            .trim()
            .to_string();
        let on_disk = std::fs::read_to_string(&path).expect("落盘文件应存在");
        assert_eq!(on_disk.chars().count(), 40_000);
        let _ = std::fs::remove_file(&path);
    }

    use super::split_media;

    #[test]
    fn splits_media_lines() {
        let (t, m) = split_media("图给你\nMEDIA:/tmp/a.png\nMEDIA:/tmp/b.pdf\n看下");
        assert_eq!(t, "图给你\n看下");
        assert_eq!(m, vec!["/tmp/a.png".to_string(), "/tmp/b.pdf".to_string()]);
        // 相对路径不算
        let (t2, m2) = split_media("MEDIA:relative.png");
        assert_eq!(t2, "MEDIA:relative.png");
        assert!(m2.is_empty());
    }

    // ---------------- 以下：离线模拟通道层跨消息时序（中途插话 / 子代理完成回推） ----------------
    // 说明：CLI chat 是一次性进程、QQ/企微循环才有多消息时序，这两段此前只能真机验。
    // 这里用本地手写 mock SSE server 在单进程内驱动 agent，把两条链路都跑通。

    struct MockSse {
        port: u16,
        reqs: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }

    fn sse_body(item: &serde_json::Value) -> Vec<u8> {
        let mut lines: Vec<String> = Vec::new();
        if let Some(tcs) = item["tool_calls"].as_array() {
            let calls: Vec<serde_json::Value> = tcs
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    serde_json::json!({
                        "index": i,
                        "id": c["id"],
                        "type": "function",
                        "function": {"name": c["tool"], "arguments": c["arguments"].to_string()}
                    })
                })
                .collect();
            lines.push(format!(
                "data: {}",
                serde_json::json!({"choices": [{"index": 0, "delta": {"tool_calls": calls}}]})
            ));
            lines.push(String::new());
        } else {
            let text = item["text"].as_str().unwrap_or("");
            lines.push(format!(
                "data: {}",
                serde_json::json!({"choices": [{"index": 0, "delta": {"content": text}}]})
            ));
            lines.push(String::new());
        }
        lines.push("data: [DONE]".into());
        lines.push(String::new());
        lines.push(String::new());
        lines.join("\n").into_bytes()
    }

    async fn start_mock_sse(script: Vec<serde_json::Value>) -> MockSse {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let reqs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs2 = reqs.clone();
        let script = std::sync::Arc::new(script);
        let idx = std::sync::Arc::new(std::sync::Mutex::new(0usize));
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let reqs3 = reqs2.clone();
                let script3 = script.clone();
                let idx3 = idx.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut head_line = String::new();
                    let mut body_json: Option<serde_json::Value> = None;
                    // 读头 + Content-Length 指定体
                    'outer: loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                            head_line = head.lines().next().unwrap_or("").to_string();
                            let clen = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                                .unwrap_or(0);
                            while buf.len() < pos + 4 + clen {
                                let n2 = sock.read(&mut tmp).await.unwrap_or(0);
                                if n2 == 0 {
                                    break 'outer;
                                }
                                buf.extend_from_slice(&tmp[..n2]);
                            }
                            let body = &buf[pos + 4..];
                            body_json = serde_json::from_slice::<serde_json::Value>(body).ok();
                            break;
                        }
                    }
                    // 只有 POST …/chat/completions 消耗脚本并记入 reqs；
                    // /props、/models、/api/show 等能力探测请求直接 404（不消耗脚本）
                    let is_chat = head_line.starts_with("post ") && head_line.contains("chat/completions");
                    if !is_chat {
                        let body = b"{\"error\":\"not found\"}";
                        let resp = format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                        let _ = sock.shutdown().await;
                        return;
                    }
                    if let Some(v) = body_json {
                        reqs3.lock().unwrap().push(v);
                    }
                    let item = {
                        let mut g = idx3.lock().unwrap();
                        let it = script3
                            .get(*g)
                            .cloned()
                            .unwrap_or(serde_json::json!({"text": "（script 用尽）"}));
                        *g += 1;
                        it
                    };
                    let body_bytes = sse_body(&item);
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_bytes.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.write_all(&body_bytes).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        MockSse { port, reqs }
    }

    fn test_cfg(dir: &std::path::Path, port: u16) -> std::sync::Arc<crate::config::Config> {
        std::sync::Arc::new(crate::config::Config {
            model: crate::config::ModelCfg {
                api_base: format!("http://127.0.0.1:{port}/v1"),
                api_key: "x".into(),
                model: "mock".into(),
                reasoning_effort: None,
                web_tools: false,
                fallback: vec![],
                providers: vec![],
                name: None,
                tier: None,
            },
            qq: None,
            wecom: None,
            weixin: None,
            supervise: None,
            db_path: Some(dir.join("t.db").to_string_lossy().to_string()),
            tools_dir: Some(dir.join("tools").to_string_lossy().to_string()),
            skills_dir: Some(dir.join("skills").to_string_lossy().to_string()),
            context_budget: None,
            context_tokens: None,
            context_window: None,
            context_cap_tokens: None,
            context_auto: None,
            keep_recent: Some(12),
            memory_budget: None,
            user_budget: None,
            owners: vec![],
            max_steps: None,
            turn_max_seconds: None,
            max_verify_nudges: None,
            goal_max_rounds: None,
            curator: None,
            update: None,
            mcp_servers: vec![],
            sandbox: None,
            selfheal: None,
            link: None,
            dashboard: None,
            approvals_mode: None,
            approve_deny: None,
            denial_breaker_threshold: None,
            approve_ttl_days: None,
            retain_tool_outputs: None,
            idle_tool_clear_minutes: None,
            away_summary_hours: None,
            extract_memories: None,
            auto_dream: None,
            auto_dream_hours: None,
            skill_review: None,
            skill_review_iters: None,
            memory_write_approval: None,
            skills_write_approval: None,
            review_max_input_tokens: None,
            review_defer: None,
            review_defer_settle_secs: None,
            review_defer_max_age_secs: None,
        })
    }

    #[tokio::test]
    async fn steer_injected_while_tool_running() {
        let dir = std::env::temp_dir().join(format!("lyzbot_steer_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        // 不依赖宿主 ~/.lyzbot：内联写 terminal 工具 JSON（脚本路径取编译期 CARGO_MANIFEST_DIR）
        let term_py = format!("{}/tools/terminal.py", env!("CARGO_MANIFEST_DIR"));
        std::fs::write(
            dir.join("tools/terminal.json"),
            serde_json::json!({
                "name": "terminal",
                "description": "test terminal",
                "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]},
                "command": ["python3", term_py],
            })
            .to_string(),
        )
        .unwrap();
        let mock = start_mock_sse(vec![
            serde_json::json!({"tool_calls": [{"tool": "terminal", "arguments": {"command": "sleep 1.5; echo hi"}, "id": "c1"}]}),
            serde_json::json!({"text": "完成\n<evidence>\n- 需求：跑个慢命令 | 证据：tool:terminal\n</evidence>"}),
        ])
        .await;
        let cfg = test_cfg(&dir, mock.port);
        let store = crate::store::Store::open(&cfg.db_path()).unwrap();
        let reg = crate::tools::ToolRegistry::discover(&cfg.tools_dir()).unwrap();
        let outbox = std::sync::Mutex::new(Vec::new());
        let bg = std::sync::Mutex::new(Vec::new());
        let agent = crate::agents::Agent {
            cfg: &cfg,
            store: &store,
            tools: &reg,
            outbox: &outbox,
            bg_jobs: &bg,
            selfheal: false, observer: None,
            approve: None,
        };
        let session = format!("test:steer:e2e:{}", std::process::id());
        let s2 = session.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            crate::steer::push(&s2, "补充指令XYZ");
        });
        let reply = agent.run(&session, "跑个慢命令").await.unwrap();
        assert_eq!(reply.trim(), "完成");
        let reqs = mock.reqs.lock().unwrap();
        assert!(reqs.len() >= 2, "应至少 2 次模型请求，实际 {}", reqs.len());
        let first = serde_json::to_string(&reqs[0]).unwrap();
        let last = serde_json::to_string(&reqs[reqs.len() - 1]).unwrap();
        assert!(!first.contains("补充指令XYZ"), "第一次请求不该含补充");
        assert!(last.contains("补充指令XYZ"), "中途补充未注入后续上下文");
        assert!(last.contains("用户中途补充"), "缺少中途补充标注");
        drop(reqs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn smart_guardian_maps_verdicts() {
        let dir = std::env::temp_dir().join(format!("lyzbot_guardian_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        let mock = start_mock_sse(vec![
            serde_json::json!({"text": "APPROVE"}),
            serde_json::json!({"text": "DENY"}),
            serde_json::json!({"text": "ESCLATE hmm"}),
        ])
        .await;
        let cfg = test_cfg(&dir, mock.port);
        let mut smart = (*cfg).clone();
        smart.approvals_mode = Some("smart".into());
        let ask = || {
            Some(crate::agents::SmartDecision::Ask(
                "strictInlineEval：内联代码（python -c）需要单独确认".into(),
            ))
        };
        let args = r#"{"command":"python3 -c \"print(1)\""}"#;
        // APPROVE → Allow
        match crate::agents::apply_guardian(&smart, "terminal", args, ask()).await {
            Some(crate::agents::SmartDecision::Allow(r)) => assert!(r.contains("智能复核"), "{r}"),
            _ => panic!("APPROVE 应放行"),
        }
        // DENY → Deny
        assert!(matches!(
            crate::agents::apply_guardian(&smart, "terminal", args, ask()).await,
            Some(crate::agents::SmartDecision::Deny(_))
        ));
        // 答非所问 → 保持 Ask
        assert!(matches!(
            crate::agents::apply_guardian(&smart, "terminal", args, ask()).await,
            Some(crate::agents::SmartDecision::Ask(_))
        ));
        // 复核请求里带 <command> 块 + 不可信输入警示
        {
            let reqs = mock.reqs.lock().unwrap();
            let body = serde_json::to_string(&reqs[0]).unwrap();
            assert!(body.contains("<command>") && body.contains("UNTRUSTED INPUT"), "复核提示缺防护");
            assert!(body.contains("python -c"), "应带命令原文");
        }
        // strict（未配置）→ 不调模型，Ask 原样返回
        let n_before = mock.reqs.lock().unwrap().len();
        assert!(matches!(
            crate::agents::apply_guardian(&cfg, "terminal", args, ask()).await,
            Some(crate::agents::SmartDecision::Ask(_))
        ));
        assert_eq!(mock.reqs.lock().unwrap().len(), n_before, "strict 模式不应调模型");
        // Allow 原样穿过（不需要复核）
        assert!(matches!(
            crate::agents::apply_guardian(&smart, "terminal", args, Some(crate::agents::SmartDecision::Allow("x".into()))).await,
            Some(crate::agents::SmartDecision::Allow(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bg_notice_titles_and_status() {
        assert!(super::bg_looks_ok("inactive（Result=success）"));
        assert!(!super::bg_looks_ok("failed（Result=exit-code）"));
        assert!(super::bg_looks_ok("0"));
        assert!(!super::bg_looks_ok("2"));
        assert!(!super::bg_looks_ok(""));
        let job = crate::agents::BgJob { id: 0, pid: 0, cmd: "run.sh".into(), log: String::new(), rc: "unit:x".into(), created_at: 0 };
        assert!(super::bg_notice_text(&job, "inactive（Result=success）", "ok").starts_with("🔔 后台任务完成：run.sh"));
        assert!(super::bg_notice_text(&job, "failed（Result=exit-code）", "oops").starts_with("❌ 后台任务失败：run.sh"));
    }

    #[tokio::test]
    async fn bg_followup_reports_with_agent_turn() {
        let dir = std::env::temp_dir().join(format!("lyzbot_bg_followup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        let mock = start_mock_sse(vec![serde_json::json!({"text": "后台任务失败：KOR01 重名，建议改名重跑"})]).await;
        let cfg = test_cfg(&dir, mock.port);
        let session = format!("test:bgf:{}", std::process::id());
        let exec = crate::exec::SessionExec::new();
        let job = crate::agents::BgJob { id: 0, pid: 0, cmd: "upload_csv.py".into(), log: String::new(), rc: "unit:apgp1-upload".into(), created_at: 0 };
        let r = super::bg_followup(&session, &cfg, &exec, &job, "failed（Result=exit-code）", "boom tail").await;
        assert!(r.as_deref().unwrap_or("").contains("KOR01 重名"), "{r:?}");
        {
            let reqs = mock.reqs.lock().unwrap();
            let body = serde_json::to_string(&reqs[reqs.len() - 1]).unwrap();
            let head: String = body.chars().take(300).collect();
            assert!(body.contains("后台任务结束通知") || body.contains("后台任务失败"), "提示里应带后台任务通知: {head}");
            assert!(body.contains("失败"), "提示应带失败语义: {head}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subagent_followup_integrates_finished_result() {
        let dir = std::env::temp_dir().join(format!("lyzbot_followup_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        let mock = start_mock_sse(vec![serde_json::json!({"text": "整合：/tmp 有 3 个文件"})]).await;
        let cfg = test_cfg(&dir, mock.port);
        let session = format!("test:followup:{}", std::process::id());
        let id = crate::subagents::register(&session, "统计 /tmp 文件数");
        crate::subagents::finish(&id, Ok("/tmp 有 3 个文件".into()));
        let exec = crate::exec::SessionExec::new();
        let r = crate::run_subagent_followup(&session, &cfg, &exec).await;
        let text = r.expect("应返回整合回复");
        assert!(text.contains("整合"), "回复未整合: {text}");
        let reqs = mock.reqs.lock().unwrap();
        let body = serde_json::to_string(&reqs[reqs.len() - 1]).unwrap();
        assert!(body.contains("子代理 sub-"), "请求里缺子代理结果标记");
        assert!(body.contains("/tmp 有 3 个文件"), "请求里缺子代理结果正文");
        drop(reqs);
        // 没有已完成的子代理 → None
        assert!(crate::run_subagent_followup(&session, &cfg, &exec).await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn subagent_resume_from_db() {
        let dir = std::env::temp_dir().join(format!("lyzbot_resume_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        let mock = start_mock_sse(vec![serde_json::json!({"text": "续跑完成的结果"})]).await;
        let cfg = test_cfg(&dir, mock.port);
        let store = crate::store::Store::open(&cfg.db_path()).unwrap();
        let s_running = format!("test:resume:run:{}", std::process::id());
        let s_done = format!("test:resume:done:{}", std::process::id());
        store.sub_add("sub-777", &s_running, "续跑任务", "", "").unwrap();
        store.sub_add("sub-778", &s_done, "上次完成", "", "").unwrap();
        store.sub_finish("sub-778", "done", "上次的结果").unwrap();
        let sessions = crate::restore_subagents(&cfg, "test:resume:");
        assert_eq!(sessions.len(), 2, "{sessions:?}");
        // 等续跑任务结束
        for _ in 0..200 {
            if crate::subagents::running(&s_running) == 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(crate::subagents::running(&s_running), 0, "续跑任务应已结束");
        let fin_run = crate::subagents::take_finished(&s_running);
        assert!(
            fin_run.iter().any(|(id, _, t)| id == "sub-777" && t.contains("续跑完成的结果")),
            "{fin_run:?}"
        );
        // done 行 → 直接回填终态可取走
        let fin_done = crate::subagents::take_finished(&s_done);
        assert!(
            fin_done.iter().any(|(id, _, t)| id == "sub-778" && t.contains("上次的结果")),
            "{fin_done:?}"
        );
        // 持久化行已更新为终态
        let rows = crate::store::Store::open(&cfg.db_path()).unwrap().sub_rows_prefix("test:resume:").unwrap();
        assert!(
            rows.iter().any(|r| r.id == "sub-777" && r.state == "done" && r.result.contains("续跑完成")),
            "{rows:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subagent_builtin_tools_safe() {
        let dir = std::env::temp_dir().join(format!("lyzbot_subbuiltin_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        std::fs::write(dir.join("skills/demo.md"), "---\ndescription: 演示技能\n---\n正文内容").unwrap();
        let cfg = test_cfg(&dir, 1);
        let store = crate::store::Store::open(&cfg.db_path()).unwrap();
        let reg = crate::tools::ToolRegistry::discover(&cfg.tools_dir()).unwrap();
        let outbox = std::sync::Mutex::new(Vec::new());
        let bg = std::sync::Mutex::new(Vec::new());
        let ag = crate::agents::Agent {
            cfg: &cfg,
            store: &store,
            tools: &reg,
            outbox: &outbox,
            bg_jobs: &bg,
            selfheal: false, observer: None,
            approve: None,
        };
        let l = ag.builtin_safe("skills_list", "{}").unwrap();
        assert!(l.contains("demo — 演示技能"), "{l}");
        let v = ag.builtin_safe("skill_view", r#"{"name":"demo"}"#).unwrap();
        assert!(v.contains("正文内容"));
        std::fs::create_dir_all(dir.join("skills/demo/references")).unwrap();
        std::fs::write(dir.join("skills/demo/references/a.md"), "参考A").unwrap();
        let f = ag
            .builtin_safe("skill_view", r#"{"name":"demo","file_path":"references/a.md"}"#)
            .unwrap();
        assert!(f.contains("参考A"), "{f}");
        let r = ag
            .builtin_safe("remember", r#"{"content":"子代理记住的事","store":"memory"}"#)
            .unwrap();
        assert!(r.contains("已记住"), "{r}");
        store.add_message("s1", "user", "查找暗号：蓝鲸计划").unwrap();
        let h = ag.builtin_safe("search_history", r#"{"query":"蓝鲸计划"}"#).unwrap();
        assert!(h.contains("[s1]") && h.contains("蓝鲸计划"), "{h}");
        // 通道类内置（发消息/提问）对子代理不可用 → None
        assert!(ag.builtin_safe("send_media", "{}").is_none());
        assert!(ag.builtin_safe("ask_user", "{}").is_none());
        assert!(ag.builtin_safe("terminal", "{}").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bg_manage_list_and_kill() {
        let dir = std::env::temp_dir().join(format!("lyzbot_bgm_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tools")).unwrap();
        let cfg = test_cfg(&dir, 1);
        let store = crate::store::Store::open(&cfg.db_path()).unwrap();
        // 起一个长任务（模拟 terminal background）。不依赖 setsid（macOS 默认没有）
        let child = std::process::Command::new("sleep")
            .args(["30077"])
            .spawn()
            .unwrap();
        let pid = child.id() as i64;
        let rc = dir.join("x.rc").to_string_lossy().to_string();
        let log = dir.join("x.log").to_string_lossy().to_string();
        let id = store.bg_add("qq:c2c:u1", "sleep 30077", pid, &log, &rc, 1).unwrap();
        // 别的会话看不到
        assert!(crate::agents::bg_manage_op(&store, "qq:c2c:u2", r#"{"op":"list"}"#)
            .contains("没有后台任务"));
        let l = crate::agents::bg_manage_op(&store, "qq:c2c:u1", r#"{"op":"list"}"#);
        assert!(l.contains(&format!("[{id}]")) && l.contains("运行中"), "{l}");
        // 跨会话 kill 拒绝
        assert!(crate::agents::bg_manage_op(
            &store,
            "qq:c2c:u2",
            &format!(r#"{{"op":"kill","id":{id}}}"#)
        )
        .contains("不属于本会话"));
        // kill 本会话
        let k = crate::agents::bg_manage_op(
            &store,
            "qq:c2c:u1",
            &format!(r#"{{"op":"kill","id":{id}}}"#),
        );
        assert!(k.contains("已终止"), "{k}");
        std::thread::sleep(std::time::Duration::from_millis(500));
        let alive = std::process::Command::new("pgrep")
            .args(["-f", "sleep 30077"])
            .output()
            .map(|o| !o.stdout.is_empty())
            .unwrap_or(false);
        assert!(!alive, "sleep 30077 应已被杀");
        assert!(store.bg_get(id).unwrap().is_none());
        assert_eq!(store.bg_count().unwrap(), 0);
        // rc 存在 → 状态变已完成
        let id2 = store.bg_add("qq:c2c:u1", "x", 0, &log, &rc, 1).unwrap();
        std::fs::write(&rc, "0").unwrap();
        let l2 = crate::agents::bg_manage_op(&store, "qq:c2c:u1", r#"{"op":"list"}"#);
        assert!(l2.contains("已完成"), "{l2}");
        let _ = store.bg_remove(id2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cron_local_output_appends_with_stamp() {
        let dir = std::env::temp_dir().join(format!("lyzbot_cronlocal_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = crate::append_cron_local_output(&dir, 7, "0 8 * * *", "第一次结果").unwrap();
        assert_eq!(p.file_name().unwrap(), "7.md");
        crate::append_cron_local_output(&dir, 7, "0 9 * * *", "第二次结果").unwrap();
        let body = std::fs::read_to_string(&p).unwrap();
        assert!(body.contains("(0 8 * * *)") && body.contains("第一次结果"), "{body}");
        assert!(body.contains("(0 9 * * *)") && body.contains("第二次结果"), "{body}");
        assert_eq!(body.matches("## ").count(), 2, "两次运行应有两个小标题: {body}");
        // 不同 id 独立成文件
        let p2 = crate::append_cron_local_output(&dir, 8, "* * * * *", "x").unwrap();
        assert!(p2.is_file() && p2 != p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn cron_catchup_latest_only_and_no_double() {
        use crate::store::Store;
        // 固定时间基准（本地 2026-12-28 14:35），避免依赖真实当前分钟
        let now: i64 = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            tm.tm_year = 2026 - 1900;
            tm.tm_mon = 12 - 1;
            tm.tm_mday = 28;
            tm.tm_hour = 14;
            tm.tm_min = 35;
            tm.tm_isdst = -1;
            (libc::mktime(&mut tm) as i64) / 60
        };
        let p = std::env::temp_dir().join(format!("lyzbot_croncatchup_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let s = Store::open(&p).unwrap();
        // 一条每日 09:30 的 local 任务（cron_add 会把 last_run 初始化为创建时刻）
        let id = s.cron_add("30 9 * * *", "测试补跑", "local", "").unwrap();
        // 新任务不补跑创建前的历史命中：last_run=now → 无 due
        s.cron_mark_run(id, now).unwrap();
        assert_eq!(s.cron_due(now, "local").unwrap().len(), 0);

        // 模拟服务停了 3 天：上次在 12-25 09:30 触发过
        let fake_last = now - 3 * 1440;
        s.cron_mark_run(id, fake_last).unwrap();
        // tick 1：只补最近一次命中（latest-only = 今天 09:30），不是 3 条积压
        let due = s.cron_due(now, "local").unwrap();
        assert_eq!(due.len(), 1, "停 3 天只应补 1 次");
        let (row, hit) = &due[0];
        assert_eq!(row.id, id);
        assert_eq!(now - hit, 5 * 60 + 5, "应补今天 09:30 那次，滞后 5h05m");
        // 别的通道前缀不拿 local 任务
        assert_eq!(s.cron_due(now, "qq:").unwrap().len(), 0);

        // 补跑后 last_run 推进到当前分钟 → 下一 tick（含同分钟再次 tick）不再触发
        s.cron_mark_run(id, now).unwrap();
        assert_eq!(s.cron_due(now, "local").unwrap().len(), 0);
        assert_eq!(s.cron_due(now + 1, "local").unwrap().len(), 0);

        // 准点场景：last_run 在命中前 1 分钟 → 命中恰好一次；跑完同分钟不双发
        s.cron_mark_run(id, hit - 1).unwrap();
        assert_eq!(s.cron_due(*hit, "local").unwrap().len(), 1);
        s.cron_mark_run(id, *hit).unwrap();
        assert_eq!(s.cron_due(*hit, "local").unwrap().len(), 0);

        drop(s);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn model_cmd_switches_provider_and_model() {
        let dir = std::env::temp_dir().join(format!("lyzbot_modelcmd_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let base_cfg = test_cfg(&dir, 1);
        let mut cfg = (*base_cfg).clone();
        cfg.model.api_base = "https://api.deepseek.com/v1".into();
        cfg.model.api_key = "sk-main".into();
        cfg.model.model = "deepseek-flash".into();
        cfg.model.providers = vec![crate::config::ModelCfg {
            api_base: "http://127.0.0.1:8080/v1".into(),
            api_key: String::new(),
            model: "local-qwen".into(),
            reasoning_effort: None,
            web_tools: false,
            fallback: vec![],
            providers: vec![],
            name: Some("local".into()),
            tier: None,
        }];
        // 无参：列出当前模型 + 可用供应商
        let out = crate::model_command_in(&dir, "/model", &cfg).unwrap();
        assert!(out.contains("当前模型: deepseek-flash"), "{out}");
        assert!(out.contains("- local：local-qwen @ http://127.0.0.1:8080/v1"), "{out}");
        // 切供应商：写 json（整端点）
        let out = crate::model_command_in(&dir, "/model local", &cfg).unwrap();
        assert!(out.contains("已切换到供应商「local」"), "{out}");
        let js: crate::model::ModelOverride =
            serde_json::from_str(&std::fs::read_to_string(dir.join("model_override.json")).unwrap()).unwrap();
        assert_eq!(js.api_base, "http://127.0.0.1:8080/v1");
        assert_eq!(js.model, "local-qwen");
        assert_eq!(js.api_key, "");
        assert!(crate::model_command_in(&dir, "/model", &cfg).unwrap().contains("当前模型: local-qwen（供应商切换"));
        // 换模型名：沿用供应商端点 → 改 json 的 model
        let out = crate::model_command_in(&dir, "/model qwen-big", &cfg).unwrap();
        assert!(out.contains("已切换模型为: qwen-big（沿用当前供应商端点"), "{out}");
        let js: crate::model::ModelOverride =
            serde_json::from_str(&std::fs::read_to_string(dir.join("model_override.json")).unwrap()).unwrap();
        assert_eq!(js.model, "qwen-big");
        assert_eq!(js.api_base, "http://127.0.0.1:8080/v1");
        // reset：删两个覆盖
        let out = crate::model_command_in(&dir, "/model reset", &cfg).unwrap();
        assert!(out.contains("已恢复默认模型: deepseek-flash"), "{out}");
        assert!(!dir.join("model_override.json").exists());
        assert!(!dir.join("model_override.txt").exists());
        // 纯模型名（无 json 时）→ txt，不改 api_base
        let out = crate::model_command_in(&dir, "/model deepseek-reasoner", &cfg).unwrap();
        assert!(out.contains("deepseek-reasoner"), "{out}");
        assert_eq!(std::fs::read_to_string(dir.join("model_override.txt")).unwrap().trim(), "deepseek-reasoner");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 技能后台复盘端到端（离线 mock）：review fork 收到快照 → 调 skill_manage update → 技能真的被改
    #[tokio::test]
    async fn skill_review_fork_applies_skill_manage() {
        let dir = std::env::temp_dir().join(format!("lyzbot_review_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        crate::skills::save(
            &dir.join("skills"),
            "demo-skill",
            "---\nname: demo-skill\ndescription: 演示\n---\n旧内容\n",
            None,
        )
        .unwrap();
        let mock = start_mock_sse(vec![
            serde_json::json!({"tool_calls": [{"tool": "skill_manage", "arguments": {"op": "update", "name": "demo-skill", "old_string": "旧内容", "new_string": "新内容"}, "id": "r1"}]}),
            serde_json::json!({"text": "NONE"}),
        ])
        .await;
        let cfg = test_cfg(&dir, mock.port);
        let mut spawn_cfg = (*cfg).clone();
        spawn_cfg.review_defer = Some("never".into()); // 本测走立即执行路径；defer 路径见下个测试
        crate::review::spawn_skill_review(spawn_cfg, "test:review:e2e".into(), "对话快照：用户让改技能".into());
        let mut patched = false;
        for _ in 0..50 {
            if crate::skills::load(&dir.join("skills"), "demo-skill")
                .map(|c| c.contains("新内容"))
                .unwrap_or(false)
            {
                patched = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(patched, "review fork 应把 demo-skill 更新为「新内容」");
        let reqs = mock.reqs.lock().unwrap();
        assert!(reqs.len() >= 2, "review 应至少 2 次模型请求（工具调用 + 收尾），实际 {}", reqs.len());
        let first = serde_json::to_string(&reqs[0]).unwrap();
        assert!(first.contains("skill_manage"), "第一次请求应带 skill_manage 工具: {first}");
        assert!(first.contains("对话快照"), "第一次请求应带快照");
        assert!(first.contains("demo-skill"), "第一次请求应带现有技能目录");
        let second = serde_json::to_string(&reqs[1]).unwrap();
        assert!(second.contains("已更新技能 demo-skill"), "第二次请求应带回工具执行结果: {second}");
        drop(reqs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn skill_review_defer_runs_when_idle() {
        let dir = std::env::temp_dir().join(format!("lyzbot_review_defer_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        crate::skills::save(
            &dir.join("skills"),
            "defer-skill",
            "---\nname: defer-skill\ndescription: 演示\n---\n旧内容\n",
            None,
        )
        .unwrap();
        let mock = start_mock_sse(vec![
            serde_json::json!({"tool_calls": [{"tool": "skill_manage", "arguments": {"op": "update", "name": "defer-skill", "old_string": "旧内容", "new_string": "defer 新内容"}, "id": "r1"}]}),
            serde_json::json!({"text": "NONE"}),
        ])
        .await;
        let cfg = test_cfg(&dir, mock.port);
        let mut spawn_cfg = (*cfg).clone();
        // 本地 mock 端点默认 defer（auto）；把 settle 设 0 让它一空闲就跑
        spawn_cfg.review_defer = Some("auto".into());
        spawn_cfg.review_defer_settle_secs = Some(0);
        assert!(crate::review::defer_enabled(&spawn_cfg));
        crate::review::spawn_skill_review(spawn_cfg, "test:review:defer".into(), "对话快照：defer 路径".into());
        let mut patched = false;
        for _ in 0..80 {
            if crate::skills::load(&dir.join("skills"), "defer-skill")
                .map(|c| c.contains("defer 新内容"))
                .unwrap_or(false)
            {
                patched = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(patched, "defer 队列空闲后应跑复盘并更新技能");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// 企微 outbox 重投：回复发送失败/重启后留下的待投递消息，定时用主动消息重发。
/// 首次重发不加标记；已尝试过的重发加可见「可能重复」标记（at-least-once）。
fn respawn_outbox_wecom(client: &Arc<channel::wecom::WecomClient>, cfg: &Arc<config::Config>) {
    let c = client.clone();
    let _ = cfg;
    let dir = crate::config::data_dir();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            for (it, repeat) in crate::outbox::take_due(&dir, "wecom") {
                let Some(t) = channel::wecom::Target::parse(&it.target) else {
                    tracing::warn!("outbox 条目 {} target 非法: {}（丢弃）", it.id, it.target);
                    crate::outbox::finish(&dir, it.id, false, "target 解析失败");
                    continue;
                };
                let content = if repeat {
                    format!("♻️ 上次发送未确认送达，可能重复：\n\n{}", it.content)
                } else {
                    it.content.clone()
                };
                match c.send_proactive(&t, &content).await {
                    Ok(()) => {
                        tracing::info!("outbox 重投成功 id={} → {}", it.id, it.target);
                        crate::outbox::finish(&dir, it.id, true, "");
                    }
                    Err(e) => {
                        tracing::warn!("outbox 重投失败 id={}（第 {} 次）: {e}", it.id, it.attempts);
                        crate::outbox::finish(&dir, it.id, false, &e.to_string());
                    }
                }
            }
        }
    });
}
