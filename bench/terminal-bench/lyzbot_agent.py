"""Harbor agent adapter: lyzbot (https://github.com/linyize/lyzbot) on Terminal-Bench 2.0.

Usage (harbor >= 0.31, Docker running):
    export DEEPSEEK_API_KEY=sk-...            # 或 LYZBOT_API_KEY + LYZBOT_BASE_URL
    PYTHONPATH=bench/terminal-bench harbor run \
        -d terminal-bench@2.0 \
        --agent-import-path lyzbot_agent:LyzbotAgent \
        -m deepseek/deepseek-flash \
        -n 4 --jobs-dir ./tb2-lyzbot-results
"""

from __future__ import annotations

import os
import shlex
import shutil
import time
import urllib.request
from pathlib import Path
from typing import override

from harbor.agents.agent_auth_resolution import ModelConnectionSpec, ProviderAccess
from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import BaseInstalledAgent, with_prompt_template
from harbor.agents.options import InstalledAgentOptions
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext
from harbor.models.model_api_format import ModelApiFormat

# 容器里安装的 lyzbot 版本（改这里换 release；环境变量 LYZBOT_VERSION 可覆盖，如冒烟时用 0.4.1）
LYZBOT_VERSION = os.environ.get("LYZBOT_VERSION", "0.5.1")
DIST_DIR = "/opt/lyzbot-linux-x64"
LYZBOT_BIN = f"{DIST_DIR}/lyzbot"
TARBALL_URL = (
    f"https://github.com/linyize/lyzbot/releases/download/v{LYZBOT_VERSION}/"
    f"lyzbot-linux-x64-{LYZBOT_VERSION}.tar.gz"
)
# 只装核心工具（terminal/文件/搜索/执行）；browser/voice/ssh/web 等容器里用不上
TOOLS = [
    "terminal",
    "read_file",
    "write_text_file",
    "patch_file",
    "search_files",
    "find_files",
    "execute_code",
]

# pre_verify 钩子（学 Hermes pre_verify）：configure 时快照工作区原始源码 + 装 hooks/pre_verify 脚本
# （10 声明保留检查 / 20 构建检查）；模型要收尾时触发，输出非空即打回继续（lyzbot 侧重试上限 3 次）。
# 脚本实体放在 lyzbot_hooks/ 目录（纯 .py 文件，configure 时 base64 上传进容器）。
HOOKS_LOCAL_DIR = Path(__file__).resolve().parent / "lyzbot_hooks"
HOOK_FILES = ("10_stub_contract.py", "20_build_check.py")


def _pre_verify_setup_command() -> str:
    """生成在容器内跑的命令：快照工作区 + 写 hooks/pre_verify/*.py（base64 传，避开引号转义）。"""
    import base64
    import json as _json

    blob = {
        "snapshot": (HOOKS_LOCAL_DIR / "snapshot.py").read_text(encoding="utf-8"),
        "hooks": {
            n: (HOOKS_LOCAL_DIR / n).read_text(encoding="utf-8") for n in HOOK_FILES
        },
    }
    payload = base64.b64encode(_json.dumps(blob).encode()).decode()
    runner = (
        "import base64, json, os, subprocess, sys\n"
        f"d = json.loads(base64.b64decode({payload!r}))\n"
        "open('/tmp/_lyzbot_snapshot.py', 'w').write(d['snapshot'])\n"
        "subprocess.run([sys.executable, '/tmp/_lyzbot_snapshot.py'], cwd=os.getcwd())\n"
        "hd = os.path.join(os.path.expanduser('~'), '.lyzbot', 'hooks', 'pre_verify')\n"
        "os.makedirs(hd, exist_ok=True)\n"
        "for n, src in d['hooks'].items():\n"
        "    fp = os.path.join(hd, n)\n"
        "    open(fp, 'w', encoding='utf-8').write(src)\n"
        "    os.chmod(fp, 0o755)\n"
        "print('pre_verify hooks installed:', sorted(d['hooks']))\n"
    )
    return runner



class LyzbotAgent(BaseInstalledAgent):
    """Install lyzbot inside the task container and run one `lyzbot chat` turn."""

    capabilities = AgentCapabilities(base_url=True)
    options_model = InstalledAgentOptions
    MODEL_CONNECTION = ModelConnectionSpec(
        default_provider="deepseek",
        agent_provider_access=ProviderAccess(
            api_key_candidate_names=["LYZBOT_API_KEY", "DEEPSEEK_API_KEY", "OPENAI_API_KEY"],
            base_url_candidate_names=["LYZBOT_BASE_URL", "DEEPSEEK_BASE_URL", "OPENAI_BASE_URL"],
        ),
        supported_api_formats=[ModelApiFormat.OPENAI_CHAT_COMPLETIONS],
    )

    @staticmethod
    @override
    def name() -> str:
        return "lyzbot"

    @override
    def get_version_command(self) -> str | None:
        return f"{LYZBOT_BIN} --version"

    @override
    def parse_version(self, stdout: str) -> str:
        # "lyzbot 0.5.0 (git abc1234)" → "0.5.0"
        parts = stdout.strip().split()
        return parts[1] if len(parts) >= 2 else stdout.strip()

    @staticmethod
    def _local_tarball() -> Path:
        """host 侧下载 release tarball（带缓存+重试）；安装时 upload 进容器，避免容器内 curl GitHub 超时。"""
        # 本地构建的二进制直传（未发版时的回归/验证）：LYZBOT_LOCAL_TGZ=/path/lyzbot-*.tar.gz
        local = os.environ.get("LYZBOT_LOCAL_TGZ")
        if local:
            p = Path(local)
            if not p.exists() or p.stat().st_size < 1_000_000:
                raise RuntimeError(f"LYZBOT_LOCAL_TGZ 不存在或太小: {local}")
            print(f"[lyzbot] 使用本地 tarball {p}", flush=True)
            return p
        cache_dir = Path(
            os.environ.get("LYZBOT_TARBALL_CACHE", Path.home() / ".cache" / "lyzbot-tb2")
        )
        cache_dir.mkdir(parents=True, exist_ok=True)
        tgz = cache_dir / f"lyzbot-linux-x64-{LYZBOT_VERSION}.tar.gz"
        if tgz.exists() and tgz.stat().st_size > 1_000_000:
            return tgz
        last_err: Exception | None = None
        for attempt in range(4):
            try:
                print(f"[lyzbot] 下载 {TARBALL_URL} (attempt {attempt + 1})", flush=True)
                tmp = tgz.with_suffix(".part")
                with urllib.request.urlopen(TARBALL_URL, timeout=60) as r, open(tmp, "wb") as f:
                    shutil.copyfileobj(r, f)
                tmp.replace(tgz)
                return tgz
            except Exception as e:  # noqa: BLE001
                last_err = e
                time.sleep(2 + 3 * attempt)
        raise RuntimeError(f"下载 {TARBALL_URL} 失败: {last_err}")

    @override
    async def install(self, environment: BaseEnvironment) -> None:
        await self.ensure_system_dependencies(environment, ("tar", "python3"))
        tgz = self._local_tarball()
        await environment.upload_file(source_path=tgz, target_path="/tmp/lyzbot.tgz")
        await self.exec_as_root(
            environment,
            command=(
                "set -euo pipefail; "
                f"rm -rf {DIST_DIR}; mkdir -p /opt && "
                "tar xzf /tmp/lyzbot.tgz -C /opt && rm -f /tmp/lyzbot.tgz && "
                f"chmod +x {LYZBOT_BIN} && ln -sf {LYZBOT_BIN} /usr/local/bin/lyzbot && "
                f"{LYZBOT_BIN} --version"
            ),
        )
        # 初始化 ~/.lyzbot（soul / execpolicy 模板等）
        await self.exec_as_agent(environment, command="lyzbot init >/dev/null 2>&1 || true")

    def _resolve_target(self) -> tuple[str, str, str]:
        """(api_base, api_key, model) —— 从 harbor 解析好的模型连接里取。"""
        access = self.model_connection
        model = self.model_name or ""
        model_id = access.model_id or (model.split("/", 1)[1] if "/" in model else model)
        base = access.execution_base_url or access.candidate_base_url or "https://api.deepseek.com/v1"
        base = base.rstrip("/")
        if not base.endswith("/v1"):
            base += "/v1"
        return base, (access.api_key or ""), model_id

    async def _agent_home(self, environment: BaseEnvironment) -> str:
        res = await self.exec_as_agent(environment, command='printf %s "$HOME"')
        home = (res.stdout or "").strip()
        return home or "/root"

    @override
    async def configure(self, environment: BaseEnvironment) -> None:
        """每个 trial 执行一次：写 config.toml（模型/端点/key）、装核心工具 JSON、种 terminal 初始 cwd。"""
        base, key, model = self._resolve_target()
        effort = os.environ.get("LYZBOT_REASONING_EFFORT", "low")
        home = await self._agent_home(environment)
        data_dir = f"{home}/.lyzbot"

        # 1) config.toml：容器即沙箱 → danger-full-access（否则 terminal 会等审批）；
        #    步数/墙钟放宽（TB2 任务比聊天长）；显式 context_budget 关掉，让探测窗口生效
        cfg = (
            'sandbox = "danger-full-access"\n'
            "max_steps = 200\n"
            "turn_max_seconds = 3600\n\n"
            "[model]\n"
            f'api_base = "{base}"\n'
            f'api_key = "{key}"\n'
            f'model = "{model}"\n'
            # 与线上 ~/.lyzbot/config.toml 对齐；不写则服务端默认 high。
            f'reasoning_effort = "{effort}"\n'
        )
        await self._upload_config_text(
            environment,
            content=cfg,
            remote_path=f"{data_dir}/config.toml",
            filename="config.toml",
        )

        # 2) 工具 JSON：从发布包 templates/tools/*.json 替换 {PYTHON}/{LYZBOT_TOOLS} 占位符
        tools_py = (
            "import json, os, shutil, sys\n"
            f"src, dst = '{DIST_DIR}/templates/tools', '{data_dir}/tools'\n"
            f"names = {TOOLS!r}\n"
            "os.makedirs(dst, exist_ok=True)\n"
            "py = shutil.which('python3') or '/usr/bin/python3'\n"
            f"tools_dir = '{DIST_DIR}/tools'\n"
            "for n in names:\n"
            "    p = os.path.join(src, n + '.json')\n"
            "    if not os.path.exists(p):\n"
            "        print('skip', n); continue\n"
            "    s = open(p, encoding='utf-8').read()\n"
            "    s = s.replace('{PYTHON}', py).replace('{LYZBOT_TOOLS}', tools_dir)\n"
            "    json.loads(s)\n"
            "    open(os.path.join(dst, n + '.json'), 'w', encoding='utf-8').write(s)\n"
        )
        await self.exec_as_agent(
            environment,
            command="python3 - <<'PY'\n" + tools_py + "PY\n",
        )

        # 3) terminal 初始 cwd = 容器默认工作目录（lyzbot terminal 默认 cwd=~，TB 任务通常在 /app 等）
        pwd_res = await self.exec_as_agent(environment, command="pwd")
        cwd = (pwd_res.stdout or "").strip() or "/app"
        state = f'{{"cwd": "{cwd}", "env": {{}}}}'
        await self._upload_config_text(
            environment,
            content=state,
            remote_path=f"{data_dir}/terminal_state.json",
            filename="terminal_state.json",
        )

        # 4) pre_verify 钩子（学 Hermes pre_verify）：快照工作区原始源码 + 装 hooks/pre_verify 脚本
        await self.exec_as_agent(
            environment,
            command="python3 - <<'PY'\n" + _pre_verify_setup_command() + "PY\n",
            cwd=cwd,
        )

    @override
    def populate_context_post_run(self, context: AgentContext) -> None:
        # 用量可后续从 <data_dir>/lyzbot.db 的 usage 表补；先不填
        pass

    @override
    @with_prompt_template
    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        pwd_res = await self.exec_as_agent(environment, command="pwd")
        cwd = (pwd_res.stdout or "").strip() or None
        await self.exec_as_agent(
            environment,
            command=(
                f"lyzbot chat -- {shlex.quote(instruction)} "
                "2>&1 | stdbuf -oL tee /logs/agent/lyzbot.txt"
            ),
            cwd=cwd,
        )
