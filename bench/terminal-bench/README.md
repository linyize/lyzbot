# lyzbot × Terminal-Bench 2.0

用 [Harbor](https://docs.harborframework.com) 把 lyzbot 跑在官方 [Terminal-Bench 2.0](https://tbench.ai)
（89 个终端任务，每个任务独立容器 + 人工验证测试）上的适配器。

## 依赖

1. **Harbor**：`uv tool install harbor`（本机已装 0.31.0，`~/.local/bin/harbor`）
2. **Docker**（默认 sandbox 运行时）——需要 `sudo`：
   ```bash
   sudo apt-get update && sudo apt-get install -y docker.io
   sudo usermod -aG docker $USER        # 重新登录后生效；或全程 sudo 跑 harbor
   sudo systemctl enable --now docker
   ```
3. **模型 key**：默认走 DeepSeek（`export DEEPSEEK_API_KEY=sk-...`，可在
   `~/.lyzbot/config.toml` 的 `api_key` 里找回）。也可 `LYZBOT_API_KEY` + `LYZBOT_BASE_URL`
   指向任意 OpenAI 兼容端点（如本机 llama-server：`LYZBOT_BASE_URL=http://127.0.0.1:8083/v1`，
   模型名用 `-m openai/qwen4-35b-a3b`）。

## 跑

```bash
export DEEPSEEK_API_KEY=sk-...
# 全量 89 题，并发 4（先拉 89 个 docker 镜像，几十 GB，注意磁盘）
bash bench/terminal-bench/run.sh

# 冒烟：只跑一个本地任务目录（不用下载数据集）
PYTHONPATH=bench/terminal-bench harbor run \
  -t ~/.cache/harbor/tb2/terminal-bench/adaptive-rejection-sampler \
  --agent-import-path lyzbot_agent:LyzbotAgent \
  -m deepseek/deepseek-flash
```

`run.sh` 支持 env 覆盖：`MODEL=deepseek/deepseek-flash`、`N=4`（并发）、`ATTEMPTS=1`
（`--n-attempts`，可靠性用 pass^k 时调大）、`OUT=./tb2-lyzbot-results`，多余参数透传给 harbor。

## 适配器做了什么（`lyzbot_agent.py`）

- `install()`：容器内 `curl` 下载 lyzbot linux release（`LYZBOT_VERSION`，默认 0.5.0）到
  `/opt/lyzbot-linux-x64`、`ln -s /usr/local/bin/lyzbot`、`lyzbot init`
- `configure()`（每个 trial 一次）：
  - 写 `~/.lyzbot/config.toml`：`sandbox = "danger-full-access"`（容器即沙箱，否则 terminal 会等审批）、
    `max_steps = 200`、`turn_max_seconds = 1800`、`[model]` 端点/key/模型名（来自 `-m deepseek/deepseek-flash`
    经 harbor 的 MODEL_CONNECTION 解析：`DEEPSEEK_API_KEY` → `https://api.deepseek.com/v1`）
  - 从发布包 `templates/tools/*.json` 替换 `{PYTHON}`/`{LYZBOT_TOOLS}` 占位符，装核心工具
    （terminal/read_file/write_text_file/patch_file/search_files/find_files/execute_code）
  - 种 `~/.lyzbot/terminal_state.json` 的 `cwd` = 容器默认工作目录（lyzbot 的 terminal 默认 cwd 是 `~`，
    而 TB 任务一般在 `/app` 等目录）
- `run()`：`lyzbot chat "<instruction>"`，输出 tee 到 `/logs/agent/lyzbot.txt`（`/logs/agent` 是 harbor 约定）
- 校验用：`PYTHONPATH=bench/terminal-bench harbor agent auth lyzbot_agent:LyzbotAgent --json` 与
  `harbor agent schema lyzbot_agent:LyzbotAgent`

## 待补 / 已知注意

- `populate_context_post_run` 还是空（token 用量没回填；可从 `~/.lyzbot/lyzbot.db` 的 usage 表读）
- 单题 agent 超时由任务 `task.toml` `[agent] timeout_sec`（多为 900s）控制；若模型慢可提高
- 镜像拉取走 Docker Hub，国内网络需要给 dockerd 配代理或镜像加速
- 模型需支持 function calling（deepseek-flash 支持；本机 35B 也可，实测通过）
