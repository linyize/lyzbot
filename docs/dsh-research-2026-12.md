# deepseek-harness (dsh) 代码研究报告 → lyzbot 可借鉴清单

- 仓库：~/repos/deepseek-harness，0.4.0-alpha.1，commit e018ed8b（2026-12-23），MIT
- 规模：8180 个 TS 文件 / 约 179 万行；pnpm monorepo，packages/<group>/<pkg>
- 仅读源码，未安装/未运行
- 研究日期：2026-12-24（4 个并行子代理分工 + 顶层架构文档）

## 1. 架构速览

- **Cordis 插件框架**（vendor/cordis，4.2.2-alpha.3）：一切皆插件——模型适配器、工具注册表、会话日志、agent 循环本身都是 plugin，贡献 service（ctx.<key>）、typed events、可逆 effect（卸载即回滚）。无特权核心。
- **能力 seam 三段式**：Service Definition（接口）+ Provider（实现）+ Consumer（通常是模型工具）。换 provider 即换实现（fs/shell/web/sandbox/llm/subagent 同构）。
- **Profile / Bundle**：启动时按层叠 YAML 组合插件树（dsh-base + app bundle + 用户 cordis.patch.yml），`dsh --dump-config` 可看。
- **会话 = append-only 事件日志**，核心不变式 **Model-visible ⟺ logged**：模型历史由 `deriveMessages()` 从日志投影。surface 事件 5 种（system/developer/user/assistant/message、tool/result）；`surfaceOp` 为 append 或 `replace{startSeq,endSeq}`（压缩/剪枝写遮蔽记录，不删原始）。log-only 事件（turn/*、compaction/*、assistant/attempt、session/title…）永不进模型消息。
- **Turn flow**：turn = 0+ step；step = 一次模型请求 + 其工具调用。`agent/pre-step` waterfall（可 reject/rewrite）→ claim inbox → system 装配（增量 systemUpdates / 压缩后 rebuild）→ 请求 → 并行工具批次（maxParallelToolCalls=10，独占工具成屏障，结果按模型顺序写回）→ 失败 step 为未应答 tool call 补合成结果（TOOL_OUTCOME_UNKNOWN / TOOL_NOT_STARTED / ABORTED_BEFORE_DISPATCH）。
- **崩溃一致性**：session-checkpoint-policy 三个 fail-closed barrier（模型请求前 / 顶层工具体执行前 / pre-step 边界各 flush 日志）；resume 时 interruptedTurnClosers 补配对结果并把 torn tail 截断。
- **工具执行管线**：tools/pre-execute（审批/沙箱/hooks）→ 单调 guard（deny 不可翻案）→ tools/execute（around：超时/重试/指标）→ 工具体 → post-execute（可替换内容/追加 context）→ finalizeContent → tools/result。错误码 ABORTED_BEFORE_DISPATCH/ABORTED/TOOL_TIMEOUT/UNKNOWN_TOOL。
- **Inbox 三语义**：followup（下一 turn 排队）/ steer（下一步注入）/ inject（不唤醒的上下文注入）；claim 失败自动放回队头。
- **上下文注入全部为 sourced user/message 事件**：AGENTS.md 链、time-context、working-directory、@file/@session 引用等；workdir 等易变值不放 system prompt（保 KV 前缀）。
- **压缩**：工具结果剪枝（>8192 码点→4096+marker+1024 头尾保留）、摘要+引用近端（ratio 0.16 / 32768）、阈值 floor(min(W×0.8, W−O−65536))、溢出自动压缩重试 1 次、连续失败 3 次熔断、压缩边界必须工具配对平衡。
- **目标与多代理**：goal（每会话一个持久目标，CAS revision，4 相位）+ goal-round-driver（idle 时往 inbox 塞 `<goal_round>` 自动续跑，round cap 256，resume/fork 后必须人工再 arm）；subagent 有 spawn（空上下文）/ fork（父会话已完成 turn 为 seed）；team = 子代理树共享任务板（默认关）。
- 其他子系统：schedule（RRULE 定时投递到会话）、jobs（后台作业注册表+wakeup）、todo（整表替换+stale reminder）、plan-mode（软约束+exit_plan_mode 审批）、permission-presets（sandbox+approval 捆绑）、PTC run_code（代码模式工具）、extensions/plugin-manager/plugin-market、deliverables(present + 每轮变更文件)、session-projection（日志 fold 读模型+缓存）、SQLite 后端（每事件一行+派生表+30 天冷归档+analyze）。

## 2. 对 lyzbot 的可借鉴清单

lyzbot 现状（对照用）：SQLite messages 表、agents.rs 主循环（max 40 步）、子进程 JSONL 工具协议、审批 hooks、execpolicy、沙箱三档、cron、delegate_task（spawn/continue/verify）、skills 文件系统（遥测/curator/归档）、memory、压缩摘要+trim_old_tool_outputs、时间驱动旧工具清理、away 回归小结、extractMemories、autoDream、/plan、/btw、evidence 校验、RepeatGuard(3/20)、audit.jsonl、tool_calls 表（start/finish）、dashboard、三通道。

### P0（小而高价值，护栏/修复类）

| 机制 | 做法 | 成本 |
|---|---|---|
| 悬空 tool_call 修复 | 崩溃/中断后若 assistant(tool_calls) 无对应 tool 结果：resume 时补合成 error 结果，区分「已派发→副作用未知、只可重试幂等操作」与「未派发→可安全重试」两种文案（lyzbot 已有 interrupted 标记思路，缺配对修复） | ~60 行 |
| 压缩边界配对平衡校验 | 压缩/裁剪边界断言不切断 assistant(tool_calls)↔tool 结果；不满足就调边界 | ~60 行 |
| skill 双面可调用 + /name 直呼 | frontmatter `disable-model-invocation` / `user-invocable`；/name 直呼把技能体直接注入当轮，省一次 skill_view | ~60 行 |
| skill 目录注入 digest 去重 | 目录消息按 entries digest 比对，变了才重发（保 KV/cache、免历史冗余）；description 截断上限（dsh=500） | ~40 行 |
| skill 来源 rank 分层去重 | 多根目录固定优先级（project→custom→user→bundled），同名高层胜出 + warn | ~40 行 |

### P1（中价值，机制增强）

| 机制 | 要点 | 成本 |
|---|---|---|
| /goal 持久目标 + 自动续跑 | 每会话一个目标（SQLite 表 + revision CAS + active/paused/blocked/complete）；idle 时自动注入下一轮 prompt；round cap（dsh 256）；**重启/resume 后 disarm，需人工 resume**；人类消息优先让路；declare blocked 需连续 3 轮证据；子代理/非人类不能改目标 | ~300 行 |
| subagent fork 模式 | 子代理以父会话「最后一个已完成 turn」为 seed 历史（当前 in-flight turn 不含），其后不再同步；spawn（空上下文）与之并存 | ~200 行 |
| plan-mode 退出审批 | `exit_plan_mode` 工具（仅规划模式注入）→ 调 ask_user 出 Approve / Keep planning(带反馈) 按钮 → 通过后落盘退出 | ~80 行 |
| llm-retry 补强 | ①解析 Retry-After 并在策略范围内采用 ②对称抖动(±10%) ③可重试错误码显式集合（429/5xx 模板） ④context-overflow 关键词 → 路由到压缩而非重试 ⑤重试意图先落盘再等 | 各 ~80 行 |
| 循环护栏升级 | 多级阈值（3/5/8）逐级升级文案 + 引用规范化参数；排除观察类（轮询/wait）；新用户消息清零 | ~60 行 |
| spill 完善 | ①head/tail 双端保留（超预算各取一半+notice 行）②存盘失败保留原文（不把成功调用变错误）③按 session 分目录 + O_EXCL 0600 + 启动清理 30 天 | ~100 行 |
| 沙箱探测 + 被拒升级 | 启动探测隔离后端（bwrap/landlock/seatbelt）报告 full/partial；stderr 签名识别「沙箱拒绝」→ 一次性用户批准提权重放 | ~150 行 |
| 凭证/状态原子写 | tmp(0600)+fsync+rename+fsyncDir；owner-only 权限校验；「空值即缺失」 | ~60 行 |
| 每轮变更文件记录（present） | 显式交付物列表（只存路径）+ 轮级 changed-files 摘要，dashboard 可回看 | ~150 行 |
| 每工具自定义 timeoutMs | 工具定义上声明超时（web_fetch 30s / bash 不设），结构化 TOOL_TIMEOUT 错误码 | ~100 行 |

### P2（可选 / 不急）

- 派生统计表（session_* 视图：工具耗时、LLM token、压缩统计）→ dashboard 聚合免扫 messages 表
- 冷会话归档（30 天 zstd 移出热库，保留信封）
- 工具定义按 step 快照（防中途热加载漂移，UNKNOWN_TOOL 拒声明外调用）
- Cordis 式插件模型（waterfall/effect/disposer）→ 与 lyzbot 静态 hooks 架构差异大，仅记录不抄
- message 级反馈（评分/remark，永不进模型历史）
- todo 清单 + 每 64 step stale 提醒
- schedule 增强：每任务「投已有会话 vs 每次新会话」、RRULE、重启只补最近一次错过的
- 跨会话引用（@session 快照 + untrusted 包装 + `<` 转义 + 字节预算）
- tmux-context（常在 tmux 内跑才有意义）、session-title 事件化+改名钉住
- MCP manager 热增删/重启/probe、插件市场 index 格式

### 已具备 / 不值得抄

- 事件溯源全盘重写（lyzbot messages 表够用；只值得借「遮蔽记录」的语义）
- PTC run_code（需 TS 运行时+SDK 生成，投入大）
- agent-team 共享任务板（>300 行，单层 delegate 用不上）
- image-offload（lyzbot 无图像输入）、image/多模态、Office kit、桌面/Web 客户端、连接器（QQ/Lark 等 dsh-qqbot 自己那套）
- session-format 多代迁移（lyzbot 未到需要时）
- 已有类似：spill_tool_output 落盘、RepeatGuard、审批 hooks、execpolicy、三档沙箱、时间驱动清理、awaySummary、extractMemories、autoDream、[环境]块时间注入(≈time-context)、tool_calls start/finish 落盘(≈checkpoint 部分)、/plan 软强制、/btw

## 2.5 已落地（2026-12-24/25，commit 07fd0e4 / ea79fea / 3dbabc8）

- 压缩边界配对对齐 `align_pair_cut`（07fd0e4；悬空 tool_call/tool 配对两项因 lyzbot 只存 user/assistant 纯文本而不适用）
- skill 双面可调用（`disable-model-invocation` / `user-invocable`）+ `/<技能名>` 直呼 + `/skills` 标注（07fd0e4）
- spill head/tail 双端保留 + session 子目录隔离 + 30 天清理（ea79fea）
- `/goal` 持久目标自动续跑（goals 表、armed 进程内、`[GOAL_COMPLETE]`/`[GOAL_BLOCKED]` 标记、goal_max_rounds=24）（3dbabc8）
- 仍未做：subagent fork、plan exit 审批、llm-retry 的 Retry-After（已从 llm-deepseek 侧抄）、护栏 3/5/8 分级、沙箱探测+提权

## 3. 若只挑三件先做

1. 消息配对完整性三件套（悬空 tool_call 修复 + 压缩边界平衡校验）——纯护栏，便宜
2. /goal 持久目标 + 自动续跑（带 round cap 与 disarm-on-resume 安全约定）
3. skill 系统四项小改（双面可调用、/name 直呼、digest 去重、rank 分层）
