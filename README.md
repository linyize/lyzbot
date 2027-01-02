# lyzbot

[![release](https://img.shields.io/github/v/release/linyize/lyzbot)](https://github.com/linyize/lyzbot/releases)
[![platforms](https://img.shields.io/badge/platforms-linux%20%7C%20macos%20%7C%20windows-blue)](#快速开始)
[![rust](https://img.shields.io/badge/rust-1.75%2B-orange)](https://www.rust-lang.org/)
[![license](https://img.shields.io/badge/license-LicenseRef--MITNC--1.0-lightgrey)](./LICENSE)

> 低资源占用、高性能的 Rust agent harness —— 13 MB 单二进制、空闲 ≈13–15 MB/进程；
> QQ + 企业微信 + 个人微信（ClawBot 官方通道）三通道，工具走子进程 JSONL 协议。

## 特性（当前）

**通道**
- `lyzbot qq`：常驻 QQ 通道（QQ 开放平台 Bot API：WebSocket 事件 + REST 发消息；markdown 回复、流式文本、单聊「对方正在输入」、媒体分片上传）
- `lyzbot wecom`：常驻企业微信「智能机器人」长连接通道（aibot WebSocket：流式文本、模板卡片按钮、卡片更新、媒体上传、主动推送）
- `lyzbot weixin`：常驻个人微信 ClawBot 官方通道（腾讯 iLink Bot API：扫码登录 + HTTP 长轮询，文本/图片/文件/视频，CDN 媒体加解密；markdown 回复）；`lyzbot weixin login` 扫码绑定
- `lyzbot chat <prompt>`：本地调试对话

**agent loop**
- OpenAI 兼容 `/chat/completions`，**SSE 流式** + tool_calls delta 累积，主模型失败自动切 `fallback`；请求失败重试退避带抖动（尊重 Retry-After）
- 工具 = `~/.lyzbot/tools/*.json` 描述的任意可执行程序（子进程 JSONL 协议，语言无关）；支持 **deferred 工具**（`tool_search`/`tool_describe`/`tool_call` 按需发现）与 **MCP 客户端**

**上下文 / 记忆**
- 上下文预算统一口径 + 运行时自适应（`src/ctxplan.rs`）：预算 = min(窗口/2, `context_cap_tokens` 默认 96000)（显式 `context_tokens`/`context_budget` 优先）；历史超 `context_budget` 时把较旧消息压成摘要存 `summaries` 表（保留最近 `keep_recent` 条），后续只发「摘要 + 摘要之后原话」
- 上下文保护：**soft 60%** 把较早工具输出压成开头 400 字（可逆，`retain_tool_outputs` 默认最近 3 条原文），**hard 85%** 历史摘要压缩；`<data_dir>/ctx_auto.json` 自适应（压缩信号多 ×1.5 上调 / 连续 5 轮无信号 ×0.85 回落 / API 上下文超限 ×0.7 并重试一次），`/ctxreset` 清零；`lyzbot status` 显示当前预算与来源
- 双记忆库（`memory` 助手笔记 / `user` 用户画像），各自字符预算；`remember` / `forget_memory` / `patch_memory`（写入前安全检查：注入话术/不可见字符/凭据外泄直接拒绝）
- 写入审批闸（学 Hermes `write_approval`）：`memory_write_approval` / `skills_write_approval` 开启后所有记忆/技能写入（含后台抽记忆/整理/复盘）先暂存 `<data_dir>/pending/`，`/memory pending|approve|reject`、`/skills pending|diff|approve|reject` 审核才落盘；`/memory approval on|off` 即时开关；记忆 patch/remove 暂存时 pin 目标条目，批准时已变即拒
- 技能复盘成本控制：`review_max_input_tokens` 单次复盘输入 token 封顶（默认 min(窗口×75%, 600k) 或 120k 回退）；`review_defer = auto` 本地端点等空闲再跑、新快照覆盖合并排队（`review_defer_settle_secs` 20s / `review_defer_max_age_secs` 1800s）
- 技能（`skills/*/SKILL.md`）按需 `skill_view` 加载，`skill_manage` 自沉淀；技能索引缓存 + 按使用频率分层（rank）+ 摘要去重
- 提示词条件拼装：可用工具目录与规则按**实际注册工具**门控（规则 25 条，工具不在就整条略去、编号重排）；控制帧防提示注入（harness 注入的控制消息包在 `<ctrl nonce=…>` 帧里，nonce 每进程随机，工具输出/网页里的同款文字只当数据）
- `/rollback` 或 `lyzbot snapshot restore` 回滚最近一次快照（写文件工具写入前 + terminal 的 rm/mv/truncate/sed -i/重定向 执行前自动快照，<data_dir>/snapshots 保留 20 份）
- 提示词文件化：`soul.md`（人设，`lyzbot init` 生成默认模板，改文件即时生效，>2000 字截断）、`system_prompt.md` / `subagent_prompt.md` / `summary_prompt.md` 可覆盖内置提示

**运行时能力**
- SQLite（`~/.lyzbot/lyzbot.db`，WAL）存会话 / 摘要 / 记忆 / cron / 审批白名单 / 用量 / bg_jobs
- **cron 定时任务**（`cron_manage`，投递回当前会话或指定 target）；**自愈模式**（`cron add --selfheal` / `cron_manage selfheal:true`）：注入自愈合同（检查→分流→白名单自愈→挂验证）+ 工具白名单门禁（只读工具 + `[selfheal].allow` 默认 `cron`/`restart_unit`）+ 声称「已自愈」却没挂验证任务时后置告警
- **危险工具审批**：`needs_approval` + `hooks/approve/` 脚本 + 内置 **execpolicy**（`execpolicy.rules`：`allow|prompt|forbidden <token...>` 前缀规则，学 Codex）+ **沙箱三档**（`sandbox = "read-only" | "workspace-write"（默认）| "danger-full-access"`，语义层）；审批等待默认 300s（`LYZBOT_APPROVAL_TIMEOUT_SECS` 可调）；审批卡片正文可读化（terminal 显示真实换行命令，写文件只显示路径+大小）；QQ 按钮 / 企微卡片 / 微信数字回复；解释器内联代码（`python -c`/`node -e` 等）强制单独确认（strictInlineEval）；放行后启动前二次校验策略；群聊不注入记忆库；`NO_REPLY` 静默；压缩前自动把要点 flush 进记忆；工具重复循环护栏（第3次提醒/第20次拦截）；`sleep N` 轮询护栏（顶层裸 `sleep N≥2` 直接拦下，等长任务改用 `terminal background` / `systemd-run`）；QQ 入站 msg_id 去重 + 连发防抖合并（`[qq] debounce_ms`，默认 1.2s）；超长工具输出全文落盘可续读（`tool_outputs/`）；`delegate_task` 任务可带 `verify` shell 校验命令；空闲自动清理旧工具结果（`idle_tool_clear_minutes`）；隔久回来生成回归小结（`away_summary_hours`）；通道回合结束后台抽记忆/每 24h autoDream 整理（有备份）；`/plan` 规划模式；`/btw <问题>` 旁路提问（不进历史、不打断在跑任务、无工具）；`/<技能名> [请求]` 直呼技能（frontmatter 支持 disable-model-invocation / user-invocable）；`/goal <目标>` 持久目标自动续跑（armed 重启需 resume，[GOAL_COMPLETE] 停)；防卡死：模糊重复护栏（3/20 + 近似 4/10）、单轮时间预算 `turn_max_seconds`、长任务进度看门狗、退出等在途回合收尾
- **项目指令自动发现**：从 cwd 逐级向上读 `AGENTS.md`（最多 4 个 / 共 4000 字）注入 system prompt（学 Codex）
- **子代理并行**（`delegate_task`：隔离子上下文、可选 output_schema、后台运行、可 steer；子代理内多个安全工具调用并行执行、步数上限跟 `max_steps`（默认 40））
- **后台任务**（`terminal background=true` 登记 `bg_jobs`，重启可恢复，完成自动推送通知）
- **hooks** 挂载点：`before_prompt` / `after_tool` / `before_compact` / `before_model` / `approve`
- **插件包**（`plugins/<name>/{tools,hooks,skills,prompts}`）、**多 profile**（`--profile` / `LYZBOT_PROFILE`，数据按通道隔离）
- 工具层：**Rust 内置** read_file / find_files / search_files / web_search / ssh_exec(远端命令，机器白名单) / approve_echo / macos(仅 macOS：剪贴板/通知/say/mdfind/open) + harness 内置 send_media / send_voice / 记忆 / 技能 / cron 等；**Python 模板** terminal / write_text_file / patch_file / execute_code / web_fetch / vision_analyze / voice_asr / browser(Playwright) / parse_doc(PDF/Office) / cluster(只读组网)
- 运维：`doctor` 体检（含 macOS/Linux 服务段）、`optimize` 数据库维护、`service`（macOS LaunchAgent / Linux systemd --user install/status/logs/uninstall）、`status`（一览）、`pause`/`resume`（紧急暂停）、`scripts/` 附 `server_check.py`（ssh 只读巡检）与 `backup.py`（打包备份，保留最近 8 份）

## 快速开始

从 [Releases](https://github.com/linyize/lyzbot/releases) 下载对应平台包：

| 平台 | 资产 |
|---|---|
| Linux x86_64（glibc 2.35+，Ubuntu 22.04+ / Debian 12+） | `lyzbot-linux-x64-<ver>.tar.gz` |
| Linux arm64（glibc 2.35+，树莓派 4/5 64 位、鲲鹏/飞腾等国产 ARM 服务器） | `lyzbot-linux-arm64-<ver>.tar.gz` |
| Windows x64 | `lyzbot-windows-x64-<ver>.zip` |
| Windows arm64 | `lyzbot-windows-arm64-<ver>.zip` |
| macOS universal2（x86_64 + arm64） | `lyzbot-macos-universal-<ver>.zip` |

`lyzbot update` 自动按当前系统+CPU 架构挑对应资产（macOS 恒 universal）。

macOS / Linux 也可用 Homebrew：

```bash
brew tap linyize/lyzbot && brew install lyzbot
```

安装/配置详细步骤见平台文档：
[INSTALL.md（Linux）](INSTALL.md) · [INSTALL-windows.md](INSTALL-windows.md) · [INSTALL-macos.md](INSTALL-macos.md) · [UPGRADE-windows.md](UPGRADE-windows.md)

从源码构建（Rust 1.75+，Linux）：

```bash
cargo build --release      # → target/release/lyzbot（约 13 MB，无运行时依赖）
./target/release/lyzbot init
```

## CLI

| 命令 | 说明 |
|---|---|
| `qq` / `wecom` / `weixin` | 常驻通道（`qq bind` / `weixin login` 扫码绑定） |
| `chat <prompt>` | 本地调试对话 |
| `init` | 初始化 `~/.lyzbot` 目录与示例配置 |
| `tools` / `plugins` | 列出工具 / 插件包 |
| `memory` / `remember` | 双记忆库查看 / 增删改 |
| `sessions` / `usage` / `balance` / `models` | 会话历史 / token 用量 / 余额 / 模型列表 |
| `export <session> [--json] [--out f]` / `snapshot list\|restore [ts]` | 会话导出（markdown/JSON）/ 文件写前快照查看与回滚 |
| `cron` / `approve` | 定时任务（`--script` 可挂 `<data_dir>/scripts/` 脚本；`--selfheal` 自愈模式）/ 审批「始终允许」白名单 |
| `doctor` / `optimize` | 体检 / 数据库维护 |
| `service` | 常驻服务管理：macOS LaunchAgent / Linux systemd --user（install/uninstall/status/logs） |
| `profile` | 多 profile 管理（学 Hermes）：`list` / `show <名>` / `create <名> [--clone|--clone-all] [--clone-from <源>] [--clone-channels] [--no-credentials] [--no-alias] [--description 文]` / `describe <名> [描述...]` / `alias list|add <别名> <profile>|remove <别名>` / `use <名>` / `rename <旧> <新>`（default=设展示名） / `delete <名> --yes` / `export <名> [-o 文件]` / `import <档案> [--name <名>]`。profile = 独立数据目录 `~/.lyzbot/profiles/<名>`（目录里有 config.toml 才算）；`create` 默认空白——继承模型与 API key、**剥离通道凭据**（qq/wecom/weixin/owners），`--clone` 另复制 soul.md/skills/plugins；生成 `~/.local/bin/<名>` 命令别名；`use` 写粘性默认 `<base>/active_profile`（`-p/--profile` > `LYZBOT_PROFILE`/`LYZBOT_PROFILE_NAME` > 从 `LYZBOT_HOME` 指向 `<root>/profiles/<名>` 反推 > 粘性 > default）；`list` 对多 profile 共用同一通道凭据打警告；`export` 打 tar.gz 白名单（config.toml/soul.md/skills/plugins/hooks/scripts/tools/lessons——不含 lyzbot.db/登录态/浏览器缓存/备份，config.toml 机密键清空 + 文本文件兜底脱敏，默认目录落进 git 仓库会退到 `~/.lyzbot-profile-exports`）；`import` 校验越界路径/符号链接/单一顶层目录，导入后提示需重填的凭据并生成别名；`rename` 会把引用旧名的 unit/plist 就地改指向新名并 try-restart（服务名不变）；`delete` 无 `--yes` 时在终端交互式「输 profile 名确认」（非终端报错提示 `--yes`）；`delete` 会先停用并删除引用它的常驻服务再删数据（删除前写 `.deleted` 墓碑：删到一半的躯壳不列活 profile，`delete --yes` 重试或 `create` 覆盖重建；无 config.toml 且无墓碑的杂目录 create 拒绝覆盖）；每个 profile 名有互斥锁 `<base>/profiles/.lock-<名>`（create/import/delete/rename 持有，陈旧锁自动清）；名字先规范化（`My Work`→`my-work`）；`--clone-all` 全量复制除会话/登录态/浏览器缓存/备份；`profile.toml` 存 description/display_name/previous_names（list 显示 `展示名 (id)`、改名前旧名计入 previous_names）；别名校验子命令/保留名/PATH 同名命令冲突（`/usr/bin/w` 这类会拒），只删本工具生成的 wrapper；list 增「运行」（引用 unit 是否 active）与「技能」数 |
| `status` | 一览：配置/模型/通道/会话与 cron 计数/工具技能/常驻服务/是否暂停 |
| `update [--check] [--yes] [--version X.Y.Z] [--rollback]` | 自检版本 + 自升级（消费 GitHub Release；直连→gh 镜像回退，asset digest sha256 校验，装前 `--version` 干跑，rename 换 inode，`.prev` 备份可回滚；通道内 `/update` 三通道通用） |
| `pause` / `resume` | 紧急暂停（停 cron dispatch 与新消息轮次）/ 恢复 |
| `dashboard [--bind 127.0.0.1:8787] [--allow-write] [--all] [--nodes nodes.toml] [--insecure-plain-http] [--cluster-share-content]` | Web 控制台 + 节点 API（**客户端+服务端一体**）：概览/会话/用量/Cron/记忆/子代理/日志；`--all` 时顶部出「配置档」选择器（显示 `展示名 (id)`、消息数、▶ 运行中、已暂停；选过记在 localStorage 刷新后自动回到；横幅提示未完成删除墓碑与多 profile 共用 bot 凭据冲突；概览卡片显示展示名+说明），概览页有「配置档」管理表（名称/模型/通道/消息/技能/运行/状态/数据库，标 默认·当前；`--allow-write` 时有 暂停/恢复（对任意 profile）、设为默认（POST /api/profile/use，写粘性默认）、说明（POST /api/profile/describe）、改名、删除（delete 需 confirm=name 双重确认）；表上方 ＋ 新建配置档（blank/clone/clone_all，POST /api/profile/create）；这些管理动作都需 --all、记审计；另有 导出（POST /api/profile/export，≤8MB 内嵌 b64 直接下载）/ 导入档案（POST /api/profile/import，path 为服务器上 tar.gz）、命令别名条（POST /api/profile/alias/add|remove，`~/.local/bin` wrapper）、create 的 clone_channels/no_credentials 选项、以及「各节点配置档」聚合表（只读）；增删改后选择器即时同步、改名跟随当前选择、删掉当前选中的自动回退 default；看远程节点时同样有只读「配置档」选择器（按节点各自记 localStorage；远端需以 `--all` 启动才列多 profile））；默认只读；`--allow-write` 开本机写操作：pause/resume、记忆编辑、cron 启停/**新建/编辑/删除/立即执行**（结果轮询 `/api/cron/run-result`）、**会话删除**（`/api/sessions/delete`）、**模型切换与供应商管理**（`/api/model` 复用 `/model` 的 override 文件；`/api/model/provider` 增删改 `[[model.providers]]`，toml_edit 写 config.toml 保注释+写前校验+备份 .bak；`/api/model/effort` 设思考强度 none/low/high/max；均新对话立即生效）、**审批白名单管理**（`/api/approvals`：工具/规则白名单增删 + `execpolicy.rules` 编辑，保存前自动备份 .bak）、**技能/插件启停**（`/api/skills/toggle` 重命名 .md↔.md.disabled、`/api/plugins/toggle` 写 disabled 标记）、**工具启停**（`/api/tools/toggle` 写 `tools/.disabled`；`/api/tools` 带 `source/enabled/available/reason` 环境可用性检查：ssh_exec 需 machines.json+ssh、web_search 需 api_key、JSON 工具需解释器+脚本存在）、**服务重启**（`/api/service/restart`，仅已安装 unit）、`/api/doctor` 自检、`/api/env` 本机环境快照（硬件配置/OS/硬件状态 + 内网 IP / 外网 IP；按需采集+60s TTL 缓存，过期先回旧快照(`stale:true`)后台重采；Linux 零子进程、macOS/Windows 短子进程兜底；`?refresh=1` 强制重采；经 `?node=`/link 可看远程节点，概览页「环境信息」卡片）;写操作全部记 `<data_dir>/audit.jsonl`（kind=dashboard）；POST 需 `X-Requested-With: lyzbot-dashboard` 防 CSRF；`--all` 才可切其他 profile（未开时跨 profile 请求 403）；`--nodes`/`<data_dir>/nodes.toml` 联机只读看其它服务器（`?node=` 由服务端代理，远端写操作恒 403）；**非回环 bind 默认拒绝**（只有明文 HTTP，需 `--insecure-plain-http` 显式放行；推荐绑 127.0.0.1 + tailscale/WireGuard/ssh 隧道）；`--cluster-share-content` 才让集群 token 读聊天正文/记忆/日志（默认仅元数据）；token 在 `<data_dir>/dashboard_token` |
| `serve [--bind 127.0.0.1:8787] [--all] [--nodes nodes.toml] [--insecure-plain-http] [--cluster-share-content] [--link-listen addr] [--link-to host:port --link-name n --link-token t --link-pin fp]` | **服务端角色**（纯只读 Node API，无 Web UI）：`/api/*` 与 dashboard 相同，UI 资源 404；给别的 lyzbot 的 dashboard 拉取用；同样默认拒绝非回环 bind、集群 token 默认不含敏感端点；`--link-listen` = 组网链路 hub 监听（TLS1.3），`--link-to` = 节点主动出站连 hub（断线自动重连） |

### 联机只读（多服务器组网，P3）

**两类角色，每个 lyzbot 可同时充当**：

- **服务端**：任何在跑 `lyzbot dashboard` 或 `lyzbot serve` 的节点（`serve` = 无 UI 的纯只读 Node API）；`nodes.toml` 里配 `cluster_token` 后，集群内任一节点可用它只读访问本节点（集群 token **不能写**，写必须本机 `dashboard_token`）。
- **客户端**：`lyzbot dashboard` 带 `nodes.toml` 时通过 `?node=` 代理拉别的节点。

```toml
# <data_dir>/nodes.toml（或 --nodes <path>）
cluster_token = "<shared 32 hex>"    # 可选；集群只读互认（也可 cluster_token_file）

[[nodes]]
name = "strix"                       # [A-Za-z0-9_-]，不能叫 local
url = "http://127.0.0.1:8788"        # 对端 dashboard/serve 经本机隧道/回环的地址
token_file = "/path/to/strix/dashboard_token"   # 或 token = "<32 hex>"
```

- **多跳**：`?node=b:c`（最多 3 跳，重复名/非法名 400）→ A 拉 b，b 再拉自己认识的 c；每个节点只需登记邻居，不用全量。
- **`/api/nodes?tree=1`**：BFS 展开邻居的邻居（靠 cluster_token，2s/跳，失败跳过），UI 节点下拉直接列多跳节点（`c（经 b）`）。展开**只跟随本节点已登记节点的 host**（邻居上报的陌生地址不访问、也不发集群 token，防 SSRF/诱导外泄）。
- 跨机连通走 SSH 端口转发或 chisel 反向隧道（复用 443）；写操作任何跨节点路径恒 403；SSE 仅本地；不可达 502、远端 401 透传。

### 联机安全默认值

- **非回环 `--bind` 默认拒绝启动**（只有明文 HTTP，token 与聊天内容会明文过网）；显式 `--insecure-plain-http` 才放行（并在启动时打 ⚠️）。推荐：每台机只绑 `127.0.0.1`，跨机走 tailscale / WireGuard / `ssh -L`。
- **集群 token 端点分级**：`cluster_token` 默认只覆盖元数据（`status/sessions/usage/cron/subagents/profiles/skills/tools/nodes/env`）；敏感端点 `GET /api/sessions/<k>/messages`、`/api/memory`、`/api/logs` 对集群 token 一律 **403**，对端要加 `--cluster-share-content` 才开放；本机 `dashboard_token` 不受影响。
- **远端响应体上限 4MB**（`node_get` 逐块读，超限报错），防恶意/故障远端撑爆内存。
- `nodes.toml` 权限过宽（组/其他可读）时加载会给 ⚠️ 提示（建议 `chmod 600`）。

### 组网链路（TLS 长连接，不用 ssh/第三方）

不依赖 ssh 隧道也能把**内网节点**挂到**公网 hub**：内网节点主动出站建一条加密长连接，hub 经这条连接只读访问它（`?node=<节点名>`）。协议、TLS 与鉴权都在 lyzbot 内实现（`src/link.rs`，rustls + ring，TLS 1.3 自签证书 + 指纹固定）。

```bash
# hub（公网机）：serve 起只读 API + 链路监听（cluster_token 必须有：nodes.toml 顶层或 --link-token）
lyzbot serve --bind 127.0.0.1:8787 --link-listen 0.0.0.0:8788
#   → 启动打印「证书指纹 SHA-256: <64位hex>」，节点 --link-pin 用它

# 内网节点：本地只读 API + 主动连 hub（断线自动重连，1s 起退避封顶 30s）
lyzbot serve --link-to hub.example.com:8788 --link-name home \
             --link-token <同一个 cluster_token> --link-pin <hub 指纹>
```

- **双向**：一条连接两个方向都能发只读请求——hub 上 `?node=home` 看节点；节点本地也会把 hub 注册成 `hub`，`?node=hub` 反向看公网端
- **鉴权**：TLS 建连后第一帧 `hello` 带 `cluster_token`（常数时间比较），对端必须持有同一 token；集群 token 的敏感端点规则不变（messages/memory/logs 默认 403，`--cluster-share-content` 才开放）
- **证书**：hub 首次启动在 `<data_dir>/link_cert.pem`+`link_key.pem`（0600）生成自签证书并打印 SHA-256 指纹；节点用 `--link-pin` 固定，**不给 pin 则 TOFU**（首次连接记住并写 `<data_dir>/link_pin.txt`，之后指纹不符直接握手失败）
- 节点身份：`--link-name` 只是**别名（可重复）**；唯一身份是自动生成、持久化的**节点 id**（`<data_dir>/link_node_id`，`[0-9a-f]{8,32}`）。`?node=<id>` 恒可用；`?node=<别名>` 仅在别名唯一时命中，撞车返回 400 并列出候选 id
- 链路节点在 `/api/nodes` 里带 `"link": true`、`"id"`（同 `chain`）、别名 `name`、`host`（客户端主机名）、`peer`（对端 ip:port）、`url` 为空；同 id 重连自动替换旧连接；断开后自动从节点列表摘除
- 帧格式：换行分隔 JSON（`hello`/`welcome`/`req`/`res`/`ping`/`pong`），单帧上限 8MB；每 20s ping、65s 无入站帧判死

### 远程对话（节点对话：网页 ↔ 节点 agent，经链路 chat 帧）

hub 的 dashboard 新增「节点对话」标签：选一个**组网链路节点**开对话，网页聊天框直接跟节点本机的 lyzbot agent 多轮对话（文本 + markdown，不支持多媒体/文件），回复流式推送（中间叙述 `say` + 工具步骤 `tool` + 最终 `done`）。

- **新权限在节点侧**：节点 `config.toml` 加 `[link] allow_chat = true`（**默认关**）；没开的节点收到 chat 帧直接回 `节点未开启远程对话`。开着 = 授权 hub 经链路在本节点跑 agent 全套工具
- **帧**（复用 link 长连接，复用 TLS/token 鉴权）：hub→节点 `{"t":"chat","op":"open|send|approve|close","cid":..}`；节点→hub `{"t":"chat_ev","cid":..,"ev":"opened|say|tool|approval|done|error",...}`
- **审批在 hub 网页确认**，节点侧记审计：危险工具 → 节点 Approver 发 `approval` 事件 → 网页出现「允许一次 / 始终允许 / 拒绝」→ `POST /api/node/chat/approve` 回帧决定（超时按拒绝）。`ask_user` 在远程对话里跳过
- **会话落在节点本地**：session = `link:<cid>`，hub 上 `?node=<节点>` 走只读代理即可看历史
- **hub 端端点**（写操作：需 hub 开 `--allow-write` + 本机 dashboard_token + CSRF 头）：`POST /api/node/chat/open {node}` → `{cid}`；`GET /api/node/chat/stream?cid=`（SSE，只能连一次）；`POST /api/node/chat/send {cid,text}`；`POST /api/node/chat/approve {cid,decision}`；`POST /api/node/chat/close {cid}`
- 全页只有一个节点切换（顶部「节点」），「节点对话」跟随它：选本机 = dashboard 进程内直接跑 agent（session 记 `web:<cid>`，不需要组网/`allow_chat`，也**不要虚拟 MFA 验证码**）；选组网节点 = 经链路在对端执行（开 MFA 时需 6 位码，输入框仅此时显示）；只读 HTTP 节点无链路不能对话（按钮禁用并注明）
- 组网节点需 link 连接（`nodes.toml` 的 HTTP 只读节点没有长连接，不能对话）
- **虚拟 MFA（TOTP，可选但推荐）**：`lyzbot totp init` → 把打印的 base32 密钥录进手机验证器（或 otpauth URI）；**密钥文件存在即生效**（也可 `[link] chat_require_mfa = true` 强制）。生效后开新会话必须带 6 位验证码（`POST /api/node/chat/open` body 加 `"totp"`；网页自动出现输入框）；同一 30s 码不可重用（落盘防重放，跨重启）；连错 5 次封 60s 起。**加密保存**：secret 文件存 `enc:v1:<b64>`（AES-256-GCM，nonce 随机），密钥在 `<dir>/dashboard_totp.key`（0600），secret 文件 0400 只读；旧明文文件兼容读，升级后自动迁移：dashboard 启动时、`totp verify`、首次验码都会把明文 secret 原地加密（也可手动 `lyzbot totp encrypt`）；`cat`/备份里看不到明文 base32。**文件保护/防覆盖**：`lyzbot totp init` 已有密钥拒绝覆盖（`--force` 才重设，审计 `totp_reset`）；更强一层可把 `LYZBOT_TOTP_DIR` 指到 root 所有目录（如 `/etc/lyzbot/totp`，`sudo install -d -o root -g $USER -m 0750`，文件 `-o root -g $USER -m 0640` 放 secret/key/armed）——服务进程可读，同用户进程**不能改/删**，改动必须 sudo（可选再加 `sudo chattr +i`）**防重置（fail-closed）**：密钥指纹记在 `<data_dir>/dashboard_totp.armed`（`totp init` 时自动写）——之后 secret 被删/被换**不会静默关掉 MFA**，而是校验失败 403 + 审计（`mfa_secret_missing` / `mfa_secret_mismatch`）；`lyzbot totp init` 已有密钥时拒绝覆盖，确认重设加 `--force`（审计 `totp_reset`）；关闭 MFA 需显式删 secret **和** armed 文件；`lyzbot totp verify <code>` 可测试
- **登录虚拟 MFA（默认开启）**：节点有 TOTP 密钥（`lyzbot totp init`）或曾启用过（armed 标记）后，**进入 dashboard 页面本身**也要过一道 6 位验证码（`[dashboard] login_mfa = true/false` 可强制开/关）：`/?t=` → 302 `/mfa`（5 分钟 pending cookie）→ 验码后发会话 cookie（值 `token.mfa`）；裸 token cookie 一律 401；`/api/*?t=` 脚本照常可用但不种 cookie
- **写操作虚拟 MFA**：`[link] write_require_mfa = true` 或 `touch <data_dir>/dashboard_write_mfa` 后，所有 POST 写操作需请求头 `X-TOTP: <6 位验证码>`（网页自动弹框输入）；失败记审计
- **token 轮换**：`lyzbot token rotate`（重启 dashboard 生效，旧 cookie 全失效）；登录 cookie 有效期 `[dashboard] cookie_max_age_days`（默认 30）；反代 https（`X-Forwarded-Proto: https`）时 cookie 自动带 `Secure`
- **安全事件审计**：登录失败/限速封禁/MFA 失败/登录成功/chat_open 记 `<dir>/audit.jsonl`（带 IP）；节点对话发送限速（10s/10 条、单条 32KB 上限）
- **dashboard 其他安全项**：登录失败按 IP 限速（X-Forwarded-For 优先，60s 内 5 次 401 → 429，指数封禁；本机回环直连不限）；`/?t=` 页面登录后 302 去掉 URL 里的 token；响应头含 `X-Frame-Options: DENY` / CSP `frame-ancestors 'none'` / `Referrer-Policy: no-referrer`

## 工具协议（子进程 JSONL）

`~/.lyzbot/tools/<name>.json`：

```json
{
  "name": "sra_lookup",
  "description": "查询 SRA run 信息",
  "input_schema": {"type": "object", "properties": {"run": {"type": "string"}}, "required": ["run"]},
  "command": ["python3", "/path/to/sra_lookup.py"]
}
```

协议：stdin 一行 `{"id":"<call_id>","args":{...}}`；stdout 若干行
`{"type":"progress","text":"..."}`，最后一行 `{"type":"result","ok":true,"text":"..."}`。
超时 300s，超时/失败即向模型回 `ERROR: ...`。
可选字段：`deferred`（不注入 schema，走 tool_search 发现）、`needs_approval`（执行前审批）。

## 配置 `~/.lyzbot/config.toml`

```toml
owners = ["<QQ openid>", "<企微 userid>"]
[model]
api_base = "https://api.deepseek.com/v1"
api_key  = "sk-..."
model    = "deepseek-flash"
reasoning_effort = "low"   # 思考强度 none/low/high/max（默认 low）
# 可选: web_tools / fallback / context_budget / max_steps

# 多角色监督器（免管理员）：lyzbot supervise 拉起并守护这些角色，崩溃退避重启+落盘日志
# [supervise]
# roles = ["serve --bind 127.0.0.1:8820", "wecom"]   # 不写 roles 则按已配通道推导

[qq]
app_id = "..."
client_secret = "..."
# [wecom] bot_id / secret      # 企微长连接
# [weixin] ...                 # 微信 ClawBot（weixin login 自动写入）
```

## 评测

**第三方评测入口 → [docs/evaluation.md](docs/evaluation.md)**（英文）：一条 docker 命令起跑、接入任意 OpenAI 兼容模型（DeepSeek / 本地 llama-server / vLLM / Ollama）、三条可复现检查（离线自检 `bash scripts/ci.sh`：334 单测 + 45 个 e2e 脚本；单发 chat 冒烟；Terminal-Bench 适配器）、已有成绩与复现方式、报告渠道（GitHub Discussion / `🧪 第三方评测` issue 模板，欢迎负面结果）与已知限制。外部评测结果收录在 [docs/evaluations/](docs/evaluations/README.md)。

```sh
docker run --rm -e LYZBOT_API_KEY=sk-... ghcr.io/linyize/lyzbot:latest chat "reply with: ok"
```

（镜像 `ghcr.io/linyize/lyzbot:latest` / `:<version>`，含 python3 与默认工具；环境变量 `LYZBOT_API_KEY` / `LYZBOT_API_BASE` / `LYZBOT_MODEL` 首次运行生成 config.toml）

### Terminal-Bench 2.0

- Harbor 适配器 `bench/terminal-bench/lyzbot_agent.py`：把 lyzbot 装进任务容器跑官方 Terminal-Bench 2.0（deepseek-flash；支持 `LYZBOT_LOCAL_TGZ` 本地二进制直传，见 `scripts/build-glibc231-tarball.sh`）
- 固定 25 题 A/B 子集（`round4.yaml`）：v0.5.3 mean **0.720（18/25）**，历史与逐题对比见 `bench/terminal-bench/AB.md`；`bash bench/terminal-bench/ab.sh <tag>` 跑完自动对比基线
- 失败归因 `bench/terminal-bench/analyze.py`：bucket PASS / TIMEOUT / VERIFIER_FAIL / AGENT_ERR / INFRA + 信号（terminal 调用数、上下文压缩次数、证据打回、时间预算命中、API 重试、失败测试名）

## 文档

- 第三方评测指南：[docs/evaluation.md](docs/evaluation.md)（外部结果：[docs/evaluations/](docs/evaluations/README.md)）
- 技术白皮书与三方对比：[docs/whitepaper-lyzbot.md](docs/whitepaper-lyzbot.md)
- 平台安装：[Linux](INSTALL.md) / [Windows](INSTALL-windows.md) / [macOS](INSTALL-macos.md)
- 更新日志：[CHANGELOG.md](CHANGELOG.md)

## 路线图

- M1 ✅ 骨架：core loop + QQ 通道 + 子进程工具协议 + SQLite 会话
- M2 ✅ skills 按需加载 / 记忆注入策略 / 上下文压缩
- M3 ✅ cron 定时推送 / 危险工具审批
- M4 ✅ 子代理并行编排
- M5 ✅ 企业微信 + 个人微信通道 / macOS · Windows 支持 / 三平台发版

## License

[MIT + NO CLAUDE License (MITNC-1.0)](./LICENSE)（`LicenseRef-MITNC-1.0`）：
MIT 式宽松条款，适用于所有人——Anthropic, PBC 及其关联方除外。
注意这属于「source-available」而非 OSI 认可的开源许可（OSI 定义第 5 条禁止歧视特定团体）。
