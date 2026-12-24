# lyzbot 安装与配置指南（Linux 服务器）

> 目标：在一台新的 Linux 服务器上把 lyzbot（QQ / 企业微信 / 个人微信 三通道 agent harness）装好、配好、开机自启。
> 本文假设执行者可以**在该服务器上以 root 或 sudo 身份操作**，且能访问 GitHub、DeepSeek API 和 QQ/企微网络。
> 所有 `<>` 里的内容请按实际替换（如 `<USER>` = 你的 Linux 用户名）。

---

## 0. 前提检查

```bash
uname -m                      # 需要 x86_64（arm64 也可以，但方式 A 的现成二进制不适用，请用方式 B）
ldd --version | head -1       # 方式 A（拷二进制）要求 glibc >= 2.39；否则用方式 B 源码编译
python3 --version             # 需要 python3（>=3.8，基础工具只用标准库）
curl -sI https://github.com | head -1   # 确认能访问 GitHub
```

需要的网络出口：
- `github.com`（源码）/ `api.deepseek.com`（模型，若用 DeepSeek）
- `api.sgroup.qq.com` + `bots.qq.com`（QQ 通道）/ `openws.work.weixin.qq.com`（企微通道）

---

## 1. 安装方式

### 方式 A：直接拷贝二进制（最快，x86_64 + glibc≥2.39）

在**已有 lyzbot 的源机**上：

```bash
scp ~/lyzbot/target/release/lyzbot <USER>@<新机>:/tmp/lyzbot
# 可选：一起拷工具脚本
tar czf /tmp/lyzbot-tools.tgz -C ~/lyzbot tools examples
scp /tmp/lyzbot-tools.tgz <USER>@<新机>:/tmp/
```

在**新机**上：

```bash
sudo install -m 755 /tmp/lyzbot /usr/local/bin/lyzbot
lyzbot --version
# 可选：解压工具脚本到 ~/lyzbot（路径与工具 JSON 里的路径对应，见第 3 节）
mkdir -p ~/lyzbot && tar xzf /tmp/lyzbot-tools.tgz -C ~/lyzbot
```

### 方式 B：源码构建（推荐，长期可更新；任何架构）

```bash
# Debian/Ubuntu 系：sudo apt install -y build-essential git python3 curl
# RHEL/Fedora 系：   sudo dnf install -y gcc gcc-c++ make git python3 curl
curl https://sh.rustup.rs -sSf | sh -s -- -y && source ~/.cargo/env
git clone https://github.com/linyize/lyzbot ~/lyzbot
cd ~/lyzbot && cargo build --release
mkdir -p ~/.local/bin && cp target/release/lyzbot ~/.local/bin/    # 或 /usr/local/bin（确保在 PATH）
```

> ⚠ **必须克隆到 `~/lyzbot`**：语音（TTS/ASR）相关代码的 venv 路径固定为 `$HOME/lyzbot/.venv-asr/...`。
> 构建不依赖 OpenSSL（rustls + bundled SQLite），也不需要系统装 sqlite 开发包。

---

## 2. 初始化配置（~/.lyzbot）

```bash
lyzbot init            # 生成 ~/.lyzbot 目录与示例 config.toml
chmod 700 ~/.lyzbot
```

编辑 `~/.lyzbot/config.toml`。**注意：`config.toml` 顶层键（owners/max_steps 等）必须写在任何 `[section]` 之前**，写在 `[model]` 之后会被 TOML 归进该 section 而静默失效。

最小可用配置（示例见附录 B）：

```toml
owners = ["<你的QQ openid>", "<你的企微 userid>"]   # 主人白名单；空 = 不限制

[model]
api_base = "https://api.deepseek.com/v1"
api_key  = "<你的 API key>"
model    = "deepseek-flash"
```

- `owners`：非空时只有名单内发送者能触发机器人（QQ 取发消息人的 `user_openid`，企微取 `userid`）。第一次跑起来不知道自己的 openid 时，可先留空或看日志里「收到: ... session=qq:c2c:<openid>」。
- `[qq]`：用扫码绑定自动写入（见第 4 节）。
- `[wecom]`：`bot_id` / `secret`（企微后台建「API 模式长连接」机器人后填）。
- `[weixin]`（可选，一般不用写）：`base_url` / `cdn_base_url` 覆盖默认官方地址；登录凭据由 `lyzbot weixin login` 写入 `weixin_session.json`。
- 可选顶层键：`context_budget`（默认 24000）、`keep_recent`（默认 12）、`memory_budget`、`max_steps`（工具循环上限，默认 40）。

配置好后立刻用单条对话验证模型链路：

```bash
lyzbot chat "你好，介绍一下你自己"
```

---

## 3. 工具层（让模型能读写文件/跑命令）

lyzbot 的工具 = `~/.lyzbot/tools/<name>.json` 描述的任意可执行程序（JSONL 子进程协议）。
仓库里只有 `tools/*.py` 脚本；**15 个工具描述 JSON 见附录 A**。

```bash
mkdir -p ~/.lyzbot/tools
# 1) 把附录 A 里的每个 JSON 存成 ~/.lyzbot/tools/<name>.json
# 2) 工具脚本路径必须是绝对路径且真实存在。若按方式 B 克隆到 ~/lyzbot：
sed -i "s#{{HOME}}#$HOME#g" ~/.lyzbot/tools/*.json
#    若把脚本放到了别处，把上面的替换目标改成脚本所在父目录（JSON 里是 <父目录>/tools/xxx.py 形式）
# 3) 验证：
lyzbot tools
```

基础工具（terminal/read_file/write_text_file/patch_file/search_files/find_files/parse_doc/execute_code 等）只需要 `python3` 标准库。**可选**增强：

| 能力 | 需要 |
|---|---|
| `send_voice`（TTS）/ 语音转写 | `python3 -m venv ~/lyzbot/.venv-asr && ~/lyzbot/.venv-asr/bin/pip install edge-tts pilk`；系统装 `ffmpeg`；语音转写还需本地 ASR 服务（llama-server 跑 Qwen3-ASR-1.7B，端口见 `tools/voice_asr.py`） |
| `browser` / `web_fetch` 渲染降级 | `python3 -m venv ~/lyzbot/.venv-browser && ~/lyzbot/.venv-browser/bin/pip install playwright`，并装 Chrome（`channel="chrome"`） |
| `parse_doc` | `pip install pymupdf openpyxl`（不装则仅 txt/md/csv/json/docx/pptx 可用） |
| `web_search` / `web_fetch` | 读 `~/.lyzbot/config.toml` 的 `[model]`（默认走 DeepSeek 工具 API，需要 key） |

不装可选组件不影响核心对话。

---

## 4. 通道凭据

### QQ（推荐扫码）
```bash
lyzbot qq bind        # 终端会打印一条 q.qq.com 授权链接；用手机 QQ 打开 → 授权/创建机器人
```
成功后自动把 `[qq] app_id/client_secret/user_openid` 写入 `~/.lyzbot/config.toml`。
（也可以去 QQ 开放平台后台手抄 AppID/AppSecret 填进 `[qq]`。）

`[qq]` 其余全部可选，不写即官方/Hermes qqbot 插件同款默认值：

```toml
[qq]
api_base = "https://api.sgroup.qq.com"             # API 基地址（沙盒/代理可改）
token_url = "https://bots.qq.com/app/getAppAccessToken"
# gateway_url = "wss://..."                        # 直连网关（默认走 GET {api_base}/gateway 拿）
chunk_chars = 1500                                 # 单条文本分片字数
chunk_delay_ms = 300                               # 分片发送间隔（0 = 不等待）
chunked_upload_threshold_mb = 5                    # 超过多少 MB 走分片上传（≤直传 base64）
upload_part_retry_timeout_seconds = 120            # 分片 finish 重试窗口（Hermes FILE_UPLOAD_TIMEOUT 同款）
reconnect_backoff_seconds = 3                      # WS 断线重连等待
typing_enabled = true                              # 单聊处理耗时消息时显示「对方正在输入…」（input_notify，仅 C2C）
typing_seconds = 60                                # 打字提示显示时长秒（到点自动消失）
typing_debounce_seconds = 50                       # 打字提示重发间隔秒（过期前续上）
```
> 说明：Hermes qqbot 的 `dm_policy`/`group_policy`/`allow_from` 在 lyzbot 由顶层 `owners` 承担；`markdown_support` 不适用（lyzbot 文本回复走 msg_type=0 纯文本，按钮/提问才用 markdown msg_type=2）；`stt`（语音转写）lyzbot 未实现（QQ 服务端 `asr_refer_text` 自带转写文本直接用）。

### 个人微信（ClawBot 官方通道 / 腾讯 iLink Bot API）
```bash
lyzbot --profile weixin weixin login   # 打印一条微信登录链接（或扫码），用手机微信打开并确认
```
成功后凭据自动写入 `~/.lyzbot/profiles/weixin/weixin_session.json`（bot_token / ilink_bot_id / baseurl），
**无需公网 IP、无需回调域名**（长轮询出站连接）。然后启 `lyzbot weixin`（或 systemd `lyzbot-weixin.service`）。
- 要求：iOS 微信 8.0.70+（安卓灰度中）；二维码约 5 分钟有效，过期自动刷新（最多 3 次）
- 登录可能要求输入手机微信上显示的数字验证码（终端会提示）
- 会话密钥/游标/context_token 都在 profile 目录（`weixin_cursor.json` / `weixin_context.json`），重启自动续传
- 通道支持：文本、图片、文件、视频（收发都走 CDN + AES-128-ECB 加解密）；语音优先用微信服务端转写文本
- 群聊字段协议里有（`group_id`），但腾讯未公开文档化，当前按单聊实现
- 沙盒/内网出不去时可在 `[weixin]` 里改基地址；其余时序/分片项也全部可选（不写 = 既有默认值）：
```toml
[weixin]
base_url = "https://ilinkai.weixin.qq.com"          # iLink API（登录后以服务端返回 baseurl 为准）
cdn_base_url = "https://novac2c.cdn.weixin.qq.com/c2c"
long_poll_timeout_seconds = 40   # getupdates 长轮询超时
api_timeout_seconds = 15         # 普通 API 请求超时
qr_poll_timeout_seconds = 40     # 登录二维码状态轮询超时
max_qr_refresh = 3               # 二维码最多刷新次数
chunk_chars = 1800               # 单条文本分片字数
chunk_delay_ms = 150             # 分片发送间隔（0 = 不等待）
media_timeout_seconds = 120      # 媒体上传/下载超时
typing_enabled = true            # 处理耗时消息时显示「对方正在输入…」（ilink sendtyping，默认开）
typing_refresh_seconds = 3       # 打字状态刷新间隔（微信约 5 秒过期，官方插件 2 秒）
```
> Hermes weixin 插件的 `dm_policy`/`group_policy`/`allow_from` 在 lyzbot 由顶层 `owners` 承担。

### 企业微信
企微管理后台建「智能机器人 → API 模式（长连接）」，拿到 `bot_id` + `secret`，写入：

```toml
[wecom]
bot_id = "<bot_id>"
secret = "<secret>"

# 以下全部可选，不写即官方默认值（对照官方 AI Bot / Hermes wecom 插件）
websocket_url = "wss://openws.work.weixin.qq.com"  # 自定义长连接网关
heartbeat_seconds = 30            # ping 心跳间隔（官方要求定期心跳，否则服务端断连）
chunk_chars = 3500                # 单条回复分片字数（企微客户端约 4000 字拆消息）
send_rate_per_min = 30            # 每会话发送速率上限（官方 30 条/分；0 = 不限速）
send_rate_per_hour = 1000         # 每会话发送上限（官方 1000 条/小时；0 = 不限速）
upload_rate_per_min = 30          # 素材上传频率上限（官方 30 次/分；0 = 不限）
upload_rate_per_hour = 1000       # 素材上传频率上限（官方 1000 次/小时；0 = 不限）
dedupe_cache = 2000               # 入站 msgid 去重缓存条数
text_batch_delay_seconds = 0.6    # 连发/被拆分的文本合并窗口（0 = 不合并，逐条回）
text_split_delay_seconds = 2.0    # 疑似被客户端拆分的长文本继续等多久
text_split_threshold_chars = 3900 # 「疑似被拆分」的字符数阈值（贴近客户端 4000 字拆分点）
progress_enabled = true           # 耗时回复先发「正在处理…」流式占位（客户端显示打字动画；false = 旧行为）
progress_delay_seconds = 1.5      # 超过多少秒没回复才发占位（0 = 收到就发；快回复不闪占位）
progress_interval_seconds = 15    # 占位刷新间隔（内容追加「已等待 N 秒」，同时是官方流式保活）
progress_max_seconds = 540        # 占位最长秒（官方流式 10 分钟内须 finish；到点先收尾，结果另发一条）
progress_text = "⏳ 正在处理，请稍候…"
[wecom.media_max_mb]              # 出站媒体上限 MB（官方：图 10 / 视频 10 / 语音 2 / 文件 20）
image = 10
video = 10
voice = 2
file = 20
```
> 说明：Hermes wecom 插件里的 `dm_policy`/`group_policy`/`allow_from`/`groups.<id>.allow_from`（入站准入策略）在 lyzbot 里统一由 config 顶层 **`owners`**（主人白名单，QQ/企微/微信三通道共用）承担；`home_channel` 由 cron 任务的 target 直接指定；`wecom_callback`（自建应用 URL 回调模式，需公网 HTTPS）lyzbot 未实现。`stream_keepalive_*` 是增量流式回复的保活参数，lyzbot 回复走一次性 finish，不需要。
企微通道数据在独立 profile `~/.lyzbot/profiles/wecom/`（`LYZBOT_PROFILE=wecom lyzbot wecom`）；
`tools/`、`skills/` 可软链到 default：`ln -s ~/.lyzbot/tools ~/.lyzbot/profiles/wecom/tools`（同理 skills）。

> ⚠ **同一个 bot 凭据不能两台机器同时在线**（QQ/企微长连接互踢）。迁移请先停旧机的服务；要并行跑两台就再建一个 bot。

---

## 5. 常驻运行（systemd）

### 5.1 系统级 unit（推荐，开机自启最稳）

`/etc/systemd/system/lyzbot.service`：

```ini
[Unit]
Description=lyzbot QQ agent harness
After=network-online.target
Wants=network-online.target

[Service]
User=<USER>
Environment=HOME=/home/<USER>
ExecStart=/usr/local/bin/lyzbot qq
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now lyzbot
journalctl -u lyzbot -f          # 看日志
```

企微通道：复制一份 `lyzbot-wecom.service`，`ExecStart` 改
`/usr/bin/env LYZBOT_PROFILE=wecom /usr/local/bin/lyzbot wecom`，在 `[Service]` 里加 `Environment=LYZBOT_PROFILE=wecom`（同时保留 `Environment=HOME=...`）。

### 5.2 用户级 unit（无 sudo 场景，一条命令）
```bash
lyzbot service install --channel qq        # 写 ~/.config/systemd/user/lyzbot-qq.service 并 enable --now
lyzbot service status                      # 看 lyzbot-*.service 状态
lyzbot service logs --name qq --lines 80   # journalctl --user -u lyzbot-qq.service
lyzbot service uninstall --name qq
```
会打印 linger 是否开启的检查结果（未开启：`sudo loginctl enable-linger <USER>`，否则退出登录后 user manager 停止、unit 跟着停）。

手工版（和 `service install` 生成的等价）：unit 放 `~/.config/systemd/user/`，`systemctl --user daemon-reload && systemctl --user enable --now lyzbot`。

> 注：`/restart` 会话命令内部用 `systemd-run` + `systemctl --user try-restart lyzbot.service lyzbot-wecom.service lyzbot-weixin.service`，因此**用户级 unit 且 unit 名与上一致**时该命令才可用。系统级安装请直接用 `sudo systemctl restart lyzbot`。

---

## 6. 验证清单

```bash
lyzbot --version                       # ✅ 打印版本
lyzbot tools                           # ✅ 列出工具（json 加载成功）
lyzbot models                          # ✅ 能拿到模型列表（key/网络正常）
lyzbot chat "用 terminal 跑 echo hi"    # ✅ 触发一次真实工具调用并回复
lyzbot cron list                       # ✅ 定时任务表可读
journalctl -u lyzbot -n 20 --no-pager  # ✅ 服务日志无 panic/报错
```
QQ 通道起来后应看到日志「QQ 网关就绪」；企微通道看到「企微长连接订阅成功 ✅」。然后用 QQ/企微 给机器人发一条消息，日志出现「收到: ... session=...」且收到回复即全链路打通。

离线自测（可选，需 scripts/ci.sh 与 tests/）：源码安装时 `bash ~/lyzbot/scripts/ci.sh`，跑 150 个单测 + 34 个 verify 脚本 + e2e（全部用本地 mock，不花钱；需要 `~/.lyzbot/tools/*.json` 已存在）。

---

## 7. 日常运维

> **磁盘占用 · browser_profile**：`browser` 工具用持久 profile 保留登录态，首次运行约 10 MB（`~/.lyzbot/browser_profile`），每个 `session` 各一份（`browser_profile_<name>`）；长期用可清理 `rm -rf ~/.lyzbot/browser_profile*`（下次运行自动重建，只丢浏览器登录态/缓存）。

```bash
# 源码安装时更新：
cd ~/lyzbot && git pull && cargo build --release && sudo cp target/release/lyzbot /usr/local/bin/
sudo systemctl restart lyzbot            # 若跑企微通道一并 restart lyzbot-wecom
```
- 数据目录：`~/.lyzbot/`（`lyzbot.db` SQLite：messages/summaries/memories/cron/bg_jobs/usage；`tools/`；`skills/`；`media/`；`context/`）。备份直接拷目录即可。
- 迁移（带会话/记忆）：从旧机 `scp -r ~/.lyzbot <USER>@新机:`（先停两边服务）。
- `lyzbot memory` 查看/删除记忆；`lyzbot usage` 看 token 用量；`lyzbot sessions` 看会话。

## 8. 故障排查

| 现象 | 原因/处理 |
|---|---|
| 启动报 `GLIBC_2.xx not found` | 目标机 glibc 太旧 → 改用方式 B 源码编译 |
| `lyzbot tools` 为空 | `~/.lyzbot/tools/*.json` 没放或 command 绝对路径不存在；检查 `sed` 替换后的路径 |
| 工具返回 `ERROR: ...` | 对应 python 脚本缺依赖（如 parse_doc 的 pymupdf）或路径不对 |
| 发消息无反应 | `journalctl -u lyzbot` 看「收到」是否出现；检查 owners 白名单是否把你拦了（「⛔ 仅限主人」）；再看是否有「出错: model api ...」 |
| QQ 网关一直重连 | app_id/secret 错或该机器人凭据已在别处在线（互踢） |
| 企微订阅失败 | bot_id/secret 错，或后台未启用长连接模式 |
| 收到 `model api 400 ... reasoning_content` | 模型是 DeepSeek 思考模式但客户端太旧 → 升级二进制（已修复） |
| 长任务被 8 步截断 | 升级二进制；或在 config 顶层设 `max_steps = 40`（默认值） |
| `config.toml` 改了不生效 | 顶层键写在了 `[model]` 之后 → 挪到文件最前面 |

## 9. 安全注意

- `config.toml` 含 API key、QQ secret、企微 secret 明文 → `chmod 600 ~/.lyzbot/config.toml`，**绝不提交到 git**。
- `owners` 白名单务必填自己的 id（公网服务器尤其；QQ openid 并非绝对保密）。
- 服务以普通用户跑（unit 里 `User=`），不要 root。
- 需要让模型执行的工具（terminal 等）以该用户权限运行；不信任的场景放容器/VM。

---

## 附录 A：15 个内置工具的描述 JSON

把下面各段分别存成 `~/.lyzbot/tools/<name>.json`（文件名 = name），然后执行一次占位符替换：
```bash
sed -i "s#{{HOME}}#$HOME#g" ~/.lyzbot/tools/*.json
```

### approve_echo.json

```json
{
  "name": "approve_echo",
  "description": "审批流程测试工具：执行前必须用户确认（「是/否」）。实际只把参数回显，安全无害。用户说「测试审批」时调用它。",
  "input_schema": {
    "type": "object",
    "properties": {
      "x": {
        "type": "string",
        "description": "要回显的文字"
      }
    },
    "required": [
      "x"
    ]
  },
  "command": [
    "python3",
    "{{HOME}}/lyzbot/tools/approve_echo.py"
  ],
  "needs_approval": true,
  "deferred": true
}
```

### browser.json

```json
{
  "name": "browser",
  "description": "用真实 Chrome 浏览器操作网页（Playwright，headless，持久 profile 保存登录态）。适合：web_fetch 抓不到/被反爬拦的页面、要点击/填表/登录/翻页/滚动加载、要执行 JS 或截图的场景。单步用 action+参数，多步用 steps=[{action,...},...] 一次完成。动作：goto{url,wait_ms?,wait_selector?} / click{selector}（支持 text=按钮文字）/ fill{selector,text} / type{selector,text,enter?} / press{key} / scroll{times} / wait{ms} / wait_selector{selector} / text（页面可见文本）/ links（链接列表）/ html{selector?} / eval{js} / screenshot{path,full_page?} / back / forward / reload。访问国外/被墙站点传 proxy=\"http://127.0.0.1:10809\"；国内站点不传即可。支持 session 命名会话：独立 profile/登录态/锁，不同会话可并发。",
  "input_schema": {
    "type": "object",
    "properties": {
      "action": {
        "type": "string",
        "description": "单个动作：goto/click/fill/type/press/scroll/wait/wait_selector/text/links/html/eval/screenshot/back/forward/reload"
      },
      "url": {
        "type": "string",
        "description": "goto 的 URL"
      },
      "selector": {
        "type": "string",
        "description": "CSS 选择器（click/fill/type/wait_selector/html 用）；click 也支持 text=按钮文字"
      },
      "text": {
        "type": "string",
        "description": "fill/type 的文本"
      },
      "key": {
        "type": "string",
        "description": "press 的按键名（Enter/Tab/Escape...）"
      },
      "js": {
        "type": "string",
        "description": "eval 的 JS 表达式"
      },
      "path": {
        "type": "string",
        "description": "screenshot 保存路径（png）"
      },
      "ms": {
        "type": "integer",
        "description": "wait 毫秒数"
      },
      "times": {
        "type": "integer",
        "description": "scroll 次数（每次约一屏）"
      },
      "steps": {
        "type": "array",
        "items": {
          "type": "object"
        },
        "description": "多步动作数组，每步 {action, ...}，同一浏览器会话内按序执行"
      },
      "proxy": {
        "type": "string",
        "description": "代理，如 http://127.0.0.1:10809（访问国外站点时传）"
      },
      "timeout_ms": {
        "type": "integer",
        "description": "单步超时毫秒，默认 30000"
      },
      "session": {
        "type": "string",
        "description": "浏览器会话名（可选，[A-Za-z0-9_-]，≤32字）。每个会话有独立 profile（登录态互不影响）和独立锁，不同会话可并发；不传=default"
      }
    }
  },
  "command": [
    "{{HOME}}/lyzbot/.venv-browser/bin/python",
    "{{HOME}}/lyzbot/tools/browser.py"
  ],
  "deferred": true
}
```

### echo.json

```json
{
  "name": "echo",
  "description": "示例工具：回显输入参数",
  "input_schema": {
    "type": "object",
    "properties": {
      "text": {
        "type": "string"
      }
    }
  },
  "command": [
    "python3",
    "{{HOME}}/lyzbot/examples/echo_tool.py"
  ],
  "deferred": true
}
```

### execute_code.json

```json
{
  "name": "execute_code",
  "description": "执行一段 Python 代码，在代码里用 tool(\"工具名\", 参数=...) 循环批量调用其他工具并自己过滤/汇总输出（适合要处理大量数据、多次调用工具、只想看精简结果的场景）。",
  "input_schema": {"type": "object", "properties": {"code": {"type": "string", "description": "Python 源码；用 tool(name, **kwargs) 调其他工具，print() 输出要返回的内容"}, "max_output": {"type": "integer", "description": "返回文本上限（字符，默认 8000）"}}, "required": ["code"]},
  "command": ["python3", "{{HOME}}/lyzbot/tools/execute_code.py"]
}
```

### find_files.json

```json
{
  "name": "find_files",
  "description": "按文件名关键词或扩展名搜索本地文件，返回绝对路径列表（每行带文件大小）。用于需要找某个 txt/md/图片等文件时。",
  "input_schema": {
    "type": "object",
    "properties": {
      "keyword": {
        "type": "string",
        "description": "文件名包含的关键词（不区分大小写），可省略"
      },
      "ext": {
        "type": "string",
        "description": "扩展名，如 txt、md、jpg，可省略"
      },
      "dirs": {
        "type": "array",
        "items": {
          "type": "string"
        },
        "description": "搜索目录列表，默认 {{HOME}} 和 /tmp"
      },
      "max": {
        "type": "integer",
        "description": "最多返回条数，默认 20"
      }
    }
  },
  "command": [
    "python3",
    "{{HOME}}/lyzbot/tools/find_files.py"
  ]
}
```

### parse_doc.json

```json
{
  "name": "parse_doc",
  "description": "提取文档正文文本：PDF(按页)、DOCX、XLSX(各 sheet 转表格行)、PPTX、txt/md/csv/json。用户发来文档附件或要读某个 PDF/Word/Excel 时用。",
  "input_schema": {"type": "object", "properties": {"path": {"type": "string", "description": "文档绝对路径"}, "max_chars": {"type": "integer", "description": "返回文本上限（默认 8000）"}, "pages": {"type": "string", "description": "仅 PDF：页范围，如 \"1-5\""}}, "required": ["path"]},
  "command": ["python3", "{{HOME}}/lyzbot/tools/parse_doc.py"],
  "deferred": true
}
```

### patch_file.json

```json
{
  "name": "patch_file",
  "description": "对文件做替换：old_string → new_string（默认要求唯一命中，replace_all=true 全替换）。先精确匹配，未命中自动模糊匹配（忽略空白/引号差异、保留缩进）；成功返回 unified diff；自动语法检查（.py/.json/.yaml/.toml/.sh，失败会在返回里告警）。",
  "input_schema": {
    "type": "object",
    "properties": {
      "path": {
        "type": "string",
        "description": "文件绝对路径"
      },
      "old_string": {
        "type": "string",
        "description": "要被替换的原文（需与文件内容逐字符一致）"
      },
      "new_string": {
        "type": "string",
        "description": "替换后的文本"
      },
      "replace_all": {
        "type": "boolean",
        "description": "是否替换所有出现位置，默认 false"
      }
    },
    "required": [
      "path",
      "old_string",
      "new_string"
    ]
  },
  "command": [
    "python3",
    "{{HOME}}/lyzbot/tools/patch_file.py"
  ]
}
```

### read_file.json

```json
{
  "name": "read_file",
  "description": "读取文本文件，返回带行号内容（offset/limit 分页）。",
  "input_schema": {
    "type": "object",
    "properties": {
      "path": {"type": "string", "description": "文件绝对路径"},
      "offset": {"type": "integer", "description": "起始行号（1 起），默认 1"},
      "limit": {"type": "integer", "description": "最多读多少行，默认 200"}
    },
    "required": ["path"]
  },
  "command": ["python3", "{{HOME}}/lyzbot/tools/read_file.py"]
}
```

### search_files.json

```json
{
  "name": "search_files",
  "description": "搜索文件内容（正则/字面量，rg -n）或按文件名关键词找文件（target=files）。",
  "input_schema": {
    "type": "object",
    "properties": {
      "pattern": {"type": "string", "description": "内容搜索的正则，或 target=files 时的文件名关键词"},
      "path": {"type": "string", "description": "搜索根目录，默认 {{HOME}}"},
      "target": {"type": "string", "description": "content（默认）或 files"},
      "glob": {"type": "string", "description": "文件过滤 glob，如 *.py"},
      "limit": {"type": "integer", "description": "最多返回行数，默认 50"}
    },
    "required": ["pattern"]
  },
  "command": ["python3", "{{HOME}}/lyzbot/tools/search_files.py"]
}
```

### terminal.json

```json
{
  "name": "terminal",
  "description": "执行一条 shell 命令（bash -c），返回 stdout+stderr 合并输出（默认 30s 超时，上限 600s，输出过长裁剪中段）。会话状态跨调用保持（同 Hermes）：cd 切换的目录与 export 的变量下次调用沿用（显式 cwd 参数可覆盖）。background=true 时后台执行（setsid），返回 pid+日志文件路径 /tmp/lyzbot_bg/<id>.log，稍后可用 tail/ps 查进度。",
  "input_schema": {
    "type": "object",
    "properties": {
      "command": {
        "type": "string",
        "description": "要执行的 shell 命令"
      },
      "timeout": {
        "type": "integer",
        "description": "超时秒数，默认 30，最大 600"
      },
      "cwd": {
        "type": "string",
        "description": "工作目录；不传则沿用上次调用的目录（首次默认 {{HOME}}）"
      },
      "background": {
        "type": "boolean",
        "description": "true=后台执行立即返回（长任务用），输出写日志文件，需自行查进度/结果"
      }
    },
    "required": [
      "command"
    ]
  },
  "command": [
    "python3",
    "{{HOME}}/lyzbot/tools/terminal.py"
  ]
}
```

### vision_analyze.json

```json
{
  "name": "vision_analyze",
  "description": "用视觉模型分析一张图片（本地路径或 URL）：回答问题/描述内容。用户发来的图片若主模型没看到、或要分析磁盘上任意截图/照片时用它。",
  "input_schema": {"type": "object", "properties": {"image": {"type": "string", "description": "图片路径（绝对）或 http(s) URL"}, "question": {"type": "string", "description": "要问的问题，省略则描述图片"}}, "required": ["image"]},
  "command": ["python3", "{{HOME}}/lyzbot/tools/vision_analyze.py"]
}
```

### voice_asr.json

```json
{
  "name": "voice_asr",
  "description": "把音频文件（QQ 语音 silk/amr、wav、mp3 等）转写成文字（本地 Qwen3-ASR，支持中文/方言）。收到用户语音但文本没自动转写时用它。",
  "input_schema": {
    "type": "object",
    "properties": {
      "path": {
        "type": "string",
        "description": "音频文件绝对路径"
      }
    },
    "required": [
      "path"
    ]
  },
  "command": [
    "{{HOME}}/lyzbot/.venv-asr/bin/python",
    "{{HOME}}/lyzbot/tools/voice_asr.py"
  ],
  "deferred": true
}
```

### web_fetch.json

```json
{
  "name": "web_fetch",
  "description": "抓取单个网页为正文（多级降级：DeepSeek Fetch API → 直连 HTTP+HTML转文本 → Playwright 真浏览器渲染，处理 JS 页/被挡页；超 3 万字符截断）。args: url, 可选 render=true(直接用浏览器渲染) / proxy(如 http://127.0.0.1:10809 给国外站点)。",
  "input_schema": {
    "type": "object",
    "properties": {
      "url": {
        "type": "string",
        "description": "要抓取的网页 URL"
      },
      "render": {
        "type": "boolean",
        "description": "true=直接用 Playwright 渲染（跳过 API 和直连）"
      },
      "proxy": {
        "type": "string",
        "description": "可选代理，如 http://127.0.0.1:10809（国外站点用）"
      }
    },
    "required": [
      "url"
    ]
  },
  "command": [
    "python3",
    "{{HOME}}/lyzbot/tools/web_fetch.py"
  ],
  "deferred": true
}
```

### web_search.json

```json
{
  "name": "web_search",
  "description": "联网搜索网页（DeepSeek 搜索 API），返回标题/URL/摘要，可选返回正文。支持搜索语法: site:domain, -site:, OR, lang:zh, after:2025, before:2025-06。按成功请求计费(5元/千次)，非必要不滥用。",
  "input_schema": {
    "type": "object",
    "properties": {
      "query": {"type": "string", "description": "搜索词，支持 site:/OR/lang:/after:/before: 语法"},
      "count": {"type": "integer", "description": "返回条数 1-50，默认 10"},
      "need_content": {"type": "boolean", "description": "是否返回网页正文（每条截断 4000 字符），默认 false；只看摘要时别开"},
      "ori_question": {"type": "string", "description": "用户原始问题（可选，帮助理解搜索意图）"}
    },
    "required": ["query"]
  },
  "command": ["python3", "{{HOME}}/lyzbot/tools/web_search.py"]
}
```

### write_text_file.json

```json
{
  "name": "write_text_file",
  "description": "创建一个文本文件并写入内容（仅允许 /tmp 或 {{HOME}} 下）。生成文件后可用 send_media 发送。",
  "input_schema": {
    "type": "object",
    "properties": {
      "path": {"type": "string", "description": "绝对路径，如 /tmp/test.md"},
      "content": {"type": "string", "description": "文件内容"}
    },
    "required": ["path", "content"]
  },
  "command": ["python3", "{{HOME}}/lyzbot/tools/write_text_file.py"]
}
```

---

## 附录 B：config.toml 完整示例

```toml
# —— 顶层键（必须在所有 [section] 之前）——
owners = ["<QQ openid>", "<企微 userid>"]
# memory_budget = 4500       # 记忆注入预算（字符）
# user_budget = 1500         # 用户画像预算
# context_budget = 24000     # 历史字符预算（≈token），超了触发压缩
# keep_recent = 12           # 压缩时保留最近条数
# max_steps = 40             # agent 工具循环最大步数（默认 40），到上限会请模型总结收尾

[model]
api_base = "https://api.deepseek.com/v1"   # 任何 OpenAI 兼容端点
api_key = "<API key>"
model = "deepseek-flash"
reasoning_effort = "low"   # none/low/high/max；DeepSeek 思考模式强度
web_tools = true           # DeepSeek 服务端联网工具（deepseek_web_search/read_url）

# 兜底模型（主模型失败自动切换），可多组：
# [[model.fallback]]
# api_base = "https://api.example.com/v1"
# api_key  = "<key>"
# model    = "other-model"

[qq]
app_id = "<lyzbot qq bind 自动写入>"
client_secret = "<自动写入>"
user_openid = "<自动写入>"

[wecom]
bot_id = "<bot_id>"
secret = "<secret>"

# MCP server（可选，stdio）：
# [[mcp_servers]]
# name = "filesystem"
# command = "npx"
# args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/<USER>"]
```

## 附录 C：systemd unit 模板（企微通道）

`/etc/systemd/system/lyzbot-wecom.service`：

```ini
[Unit]
Description=lyzbot WeCom agent harness
After=network-online.target
Wants=network-online.target

[Service]
User=<USER>
Environment=HOME=/home/<USER>
Environment=LYZBOT_PROFILE=wecom
ExecStart=/usr/local/bin/lyzbot wecom
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
```

> `profiles/wecom/` 需要同名 `config.toml`（含 owners/[model]/[wecom]），可
> `mkdir -p ~/.lyzbot/profiles/wecom && cp ~/.lyzbot/config.toml ~/.lyzbot/profiles/wecom/ && ln -s ~/.lyzbot/tools ~/.lyzbot/profiles/wecom/tools`
> （tools 软链后新加工具两通道共享）。
