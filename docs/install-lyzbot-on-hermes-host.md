# 在已装 Hermes 的电脑上安装 lyzbot

> 适用：机器上已经有 Hermes Agent（`~/.hermes/`、`hermes-gateway.service`），现在要再装一个 lyzbot。
> 本文既给人看，也可整段交给那台机器上的 Hermes 作为任务执行（第 7 节是给 agent 的守则）。
> 版本基准：lyzbot v0.5.14。所有 `<...>` 按实际替换。

## 0. 先理解：两者是什么关系

| | Hermes | lyzbot |
|---|---|---|
| 数据目录 | `~/.hermes/` | `~/.lyzbot/` |
| 配置 | `config.yaml` | `config.toml` |
| 进程/服务 | `hermes-gateway.service` | `lyzbot-*.service`（systemd --user） |
| 定位 | 完整 agent 网关（多平台） | 低资源 Rust agent harness（QQ/企微/微信 三通道） |

**可以共存**：目录、配置、服务、进程完全独立，互不读写。
**唯一冲突是通道凭据**：同一个 QQ / 企微 bot 的凭据不能两台进程同时在线（长连接互踢）。
所以两条路二选一，事先和机主确认：

- **A. 只是装来试用/并存**：lyzbot 用自己的新 bot 凭据（`lyzbot qq bind` 新建/扫码绑定），Hermes 的通道不动。
- **B. 把 QQ 通道从 Hermes 搬到 lyzbot**：先用 Hermes 的同一套 AppID/AppSecret 填 lyzbot，**然后停掉 Hermes 的 qqbot 通道**（否则两边互踢、消息随机丢）——停 Hermes 通道属于改动现有系统，必须机主明确同意。

## 1. 前提检查

```bash
uname -srm                                 # 平台 + 架构
getconf GNU_LIBC_VERSION 2>/dev/null       # Linux 需要 glibc ≥ 2.35
python3 --version                          # 模板工具只依赖 python3 标准库
disk_free=$(df -h ~ | tail -1 | awk '{print $4}') && echo "free: $disk_free"
curl -sI https://github.com | head -1      # 能访问 GitHub
```

需要的网络出口：`github.com`（下载/自升级）、模型 API（如 `api.deepseek.com`）、`api.sgroup.qq.com` + `bots.qq.com`（QQ）、`openws.work.weixin.qq.com`（企微）。
国内机器访问 GitHub 慢/不通时，第 2 节用 `lyzbot update` 自带的镜像回退，或先配代理。

## 2. 安装二进制

### 方式 A：下载 Release 包（推荐，最快）

资产命名（v0.5.14 为例）：

| 平台 | 资产 |
|---|---|
| Linux x86_64（glibc ≥ 2.35） | `lyzbot-linux-x64-0.5.14.tar.gz` |
| Linux arm64 | `lyzbot-linux-arm64-0.5.14.tar.gz` |
| macOS universal2 | `lyzbot-macos-universal-0.5.14.zip` |
| Windows x64 / arm64 | `lyzbot-windows-x64-0.5.14.zip` / `-arm64-` |

Linux（按架构自动挑）：

```bash
ver=0.5.14
case "$(uname -m)" in
  x86_64) asset="lyzbot-linux-x64-$ver.tar.gz" ;;
  aarch64|arm64) asset="lyzbot-linux-arm64-$ver.tar.gz" ;;
  *) echo "unsupported arch"; exit 1 ;;
esac
curl -fL --retry 3 -o /tmp/$asset "https://github.com/linyize/lyzbot/releases/download/v$ver/$asset"
mkdir -p ~/.local/bin && tar xzf /tmp/$asset -C /tmp && cp /tmp/lyzbot ~/.local/bin/ && chmod +x ~/.local/bin/lyzbot
# 确保 ~/.local/bin 在 PATH（hermes 机器上通常已经在了）
export PATH="$HOME/.local/bin:$PATH"
lyzbot --version    # 应打印 lyzbot 0.5.14
```

macOS：下载 `lyzbot-macos-universal-0.5.14.zip` 解压，把二进制放到 `~/.local/bin/`（首次运行如被 Gatekeeper 拦：`xattr -d com.apple.quarantine ~/.local/bin/lyzbot`）。
Windows：见仓库 `INSTALL-windows.md`。

### 方式 B：Homebrew（macOS / Linuxbrew）

```bash
brew tap linyize/lyzbot && brew install lyzbot
```

### 方式 C：源码构建（任何架构，长期可更新）

```bash
curl https://sh.rustup.rs -sSf | sh -s -- -y && source ~/.cargo/env
git clone https://github.com/linyize/lyzbot ~/lyzbot
cd ~/lyzbot && cargo build --release
install -m 755 target/release/lyzbot ~/.local/bin/lyzbot
```

> ⚠ 源码方式**必须克隆到 `~/lyzbot`**：语音（TTS/ASR）和 browser 的 venv 路径固定为 `$HOME/lyzbot/.venv-*`。

以后升级统一 `lyzbot update`（自动按系统 + 架构挑资产，sha256 校验，自动重启服务可加 `--yes`）。

## 3. 初始化配置

```bash
lyzbot init            # 生成 ~/.lyzbot/ 与示例 config.toml
chmod 700 ~/.lyzbot && chmod 600 ~/.lyzbot/config.toml
```

### 复用 Hermes 的模型配置（省得重新找 key）

Hermes 的模型配置在 `~/.hermes/config.yaml` 的 `model:` 段（`provider` / `default` / `api_key` / `base_url`）。
对应写进 `~/.lyzbot/config.toml`：

```toml
# —— 顶层键必须在任何 [section] 之前 ——
owners = []            # 主人白名单（QQ openid / 企微 userid）；空 = 不限制，见第 5 节再填

[model]
api_base = "https://api.deepseek.com/v1"   # Hermes 里 base_url 为空时，DeepSeek 就是此默认值
api_key  = "<从 ~/.hermes/config.yaml 的 model.api_key 抄来>"
model    = "deepseek-flash"
reasoning_effort = "low"
```

> 拿 key 时只看不改：`python3 -c "import yaml;c=yaml.safe_load(open('$HOME/.hermes/config.yaml'));print(c['model'])"`。
> 别把 key 打到聊天里，也别提交到 git。
> 若 Hermes 用的不是 DeepSeek（走其他 provider），把对应的 base_url/model 抄过来即可；任何 OpenAI 兼容端点都行。

**立刻验证模型链路**（不花通道凭据、不动 Hermes）：

```bash
lyzbot models                       # 能列模型 = key/网络正常
lyzbot chat "你好，用一句话介绍你自己"   # 能回复 = 模型链路通
```

## 4. 工具层

- **Rust 内置工具**（零配置，编译进二进制）：`read_file` / `find_files` / `search_files` / `web_search` / `ssh_exec` / `send_media` / `send_voice` / `remember` / `skill_*` / `cron_manage` / `apply_patch` 等。
- **JSON 模板工具**（`~/.lyzbot/tools/<name>.json`，可执行子进程 JSONL 协议）：`terminal`、`write_text_file`、`patch_file`、`execute_code`、`web_fetch`、`vision_analyze`、`parse_doc`、`browser`、`voice_asr`。仓库里只有 `tools/*.py` 脚本，**9 个 JSON 定义在仓库 `INSTALL.md` 的「附录 A」**，逐个存成文件后替换占位符：

```bash
mkdir -p ~/.lyzbot/tools
# 1) 把 INSTALL.md 附录 A 的 9 个 JSON 分别存成 ~/.lyzbot/tools/<name>.json
# 2) 脚本路径替换成真实 HOME（脚本在 ~/lyzbot/tools/*.py）
sed -i "s#{{HOME}}#$HOME#g" ~/.lyzbot/tools/*.json
# 3) 验证
lyzbot tools        # 应列出上面 9 个 + 内置工具，且无加载报错
```

只放 `terminal` / `write_text_file` / `patch_file` / `execute_code` 这 4 个也够日常用；其余按需。
可选增强（不影响核心对话）：`parse_doc` 需 `pip install pymupdf openpyxl`；`browser`/`web_fetch` 渲染需 playwright venv（`python3 -m venv ~/lyzbot/.venv-browser && ~/lyzbot/.venv-browser/bin/pip install playwright`）；`voice_asr` 需 ASR 服务 + `~/lyzbot/.venv-asr`。

## 5. 通道凭据（QQ 举例）

### 5a. 用新 bot（推荐，和 Hermes 零冲突）

```bash
lyzbot qq bind      # 终端打印 q.qq.com 授权链接 → 手机 QQ 打开并授权
```

成功后自动把 `[qq] app_id / client_secret / user_openid` 写进 `~/.lyzbot/config.toml`。

### 5b. 沿用 Hermes 现有的 QQ bot（仅当机主明确要求把通道搬过来）

- 从 Hermes 侧取同一个 AppID / AppSecret（Hermes qqbot 插件的凭据配置）填进 lyzbot `[qq]`。
- **必须先停 Hermes 的 qqbot 通道**（停 gateway 或禁用 qqbot 平台），否则同一个 bot 两个长连接互踢。
- 启动 lyzbot 后观察日志出现「QQ 网关就绪」，再给 bot 发消息确认回复。

### 认主人

`owners` 非空时只有名单内发送者能触发机器人。第一次不知道自己的 openid：

```bash
# config.toml 先 owners = []，启动后给 bot 发一条消息，看日志：
lyzbot service logs --name qq --lines 50 | grep "收到"
# 形如：收到: 你好 session=qq:c2c:<openid>
# 把 <openid> 填进 config.toml 顶层的 owners = ["<openid>"]，再重启服务
```

企微：企微管理后台建「智能机器人 → API 模式（长连接）」，`bot_id`/`secret` 写进 `[wecom]`；个人微信：`lyzbot --profile weixin weixin login` 扫码。

> ⚠ `config.toml` 里全是明文 secret：`chmod 600 ~/.lyzbot/config.toml`，别提交 git。
> ⚠ 顶层键（`owners` / `max_steps` 等）**必须写在所有 `[section]` 之前**，写在 `[model]` 后面会被 TOML 归进该 section 而静默失效。

## 6. 常驻运行 + 验证

```bash
# 用户级 systemd（无需 sudo；一条命令写 unit 并 enable --now）
lyzbot service install --channel qq
#   输出若提示 linger 未开：sudo loginctl enable-linger <USER>（否则退出登录后服务会停）
lyzbot status                       # 一览：配置/模型/通道/服务/是否暂停
lyzbot service status               # lyzbot-*.service 是否 active
lyzbot service logs --name qq --lines 80
```

验证清单：

```bash
lyzbot --version                     # ✅ 0.5.14
lyzbot tools                         # ✅ 工具加载正常
lyzbot models                        # ✅ key/网络正常
lyzbot chat "用 terminal 跑 echo hi"  # ✅ 触发真实工具调用并回复
lyzbot cron list                     # ✅ 定时任务表可读
```

然后在 QQ 上给 bot 发一条消息：日志出现「收到: … session=…」并得到回复 = 全链路打通。

## 7. 与 Hermes 共存的注意事项（给执行安装的 agent 的守则）

1. **只增不改**：不改 `~/.hermes/` 下任何文件、不重启/停止 `hermes-gateway.service`、不卸载 Hermes，除非机主明确要求；模型 key 与 bot 凭据**只读复用**。
2. **不双开同一 bot 凭据**：要沿用 Hermes 的 QQ/企微 bot，必须先征得同意再停 Hermes 对应通道，停之前确认 lyzbot 侧配置无误（先 `lyzbot tools` / `lyzbot chat` 都通过、配置写好了再切换，减少停机）。
3. **目录隔离**：lyzbot 的数据目录永远是 `~/.lyzbot`；不要把 `tools_dir`/`skills_dir` 指到 `~/.hermes/` 下（会变的框架目录），要搬技能就拷过来。
4. **不碰端口**：lyzbot dashboard 默认 `127.0.0.1:8787`，若已被占（比如 Hermes 的 dashboard）就换端口 `lyzbot dashboard --bind 127.0.0.1:8788`，不要杀占用进程。
5. **凭据不外泄**：key/secret 只写进 `~/.lyzbot/config.toml`（chmod 600），不要回显到聊天记录里。
6. **先干跑验证再装服务**：`lyzbot chat` 通过后再 `lyzbot service install`；每步做完核对输出，别只看命令退出码。
7. **失败不硬推**：某步卡住（如 GitHub 下载超时）如实报告并给替代方案（代理 / 镜像 / 源码构建），不要伪造输出。

## 8. 排错速查

| 现象 | 处理 |
|---|---|
| `GLIBC_2.xx not found` | 系统太旧 → 改用源码构建（方式 C） |
| `lyzbot tools` 为空/少 | `~/.lyzbot/tools/*.json` 没建或 `{{HOME}}` 没替换；检查 `command` 里的绝对路径 |
| 发 QQ 消息无反应 | `lyzbot service logs --name qq` 看有无「收到」；有无「⛔ 仅限主人」（owners 没把自己加上）；有无 model api 报错 |
| QQ 网关一直重连 | app_id/secret 错，或该 bot 凭据在别处（可能 Hermes）还在线互踢 |
| 配置改了不生效 | 顶层键写在 `[model]` 之后了 → 挪到文件最前 |
| 用户级服务退出登录就停 | `sudo loginctl enable-linger <USER>` |
| config.toml 里 `~` 不展开 | 0.5.13+ 已修；老版本升级 `lyzbot update` |

## 参考

- 仓库：https://github.com/linyize/lyzbot （README、INSTALL.md / INSTALL-macos.md / INSTALL-windows.md、CHANGELOG.md）
- Releases：https://github.com/linyize/lyzbot/releases
- Homebrew tap：`linyize/lyzbot`
