#!/usr/bin/env bash
# lyzbot 评测入口（第三方复现用）—— 详见 docs/evaluation.md
#
#   bash bench/eval.sh ci                 # 离线自检：334 单测 + 45 个 e2e 脚本（无需模型/网络，~3 分钟）
#   bash bench/eval.sh smoke              # 单发 chat 冒烟（需模型：LYZBOT_API_KEY / LYZBOT_MODEL / LYZBOT_API_BASE，
#                                         #   或已有 ~/.lyzbot/config.toml）
#   bash bench/eval.sh terminal-bench [tag]   # Terminal-Bench 2.0 固定 25 题 A/B（需 harbor + Docker + 模型 key）
#   bash bench/eval.sh all                # ci + smoke（有 key 时）
#
# 依赖：ci → cargo；smoke → lyzbot 二进制（PATH 或 LYZBOT_BIN）；terminal-bench → harbor + docker
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${LYZBOT_BIN:-$(command -v lyzbot || echo "$ROOT/target/release/lyzbot")}"

usage() { sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'; }

cmd_ci() {
    echo "== 离线自检（scripts/ci.sh）"
    cd "$ROOT" && bash scripts/ci.sh
}

cmd_smoke() {
    if [ ! -x "$BIN" ]; then
        echo "❌ 找不到 lyzbot 二进制（先 cargo build --release 或设 LYZBOT_BIN）" >&2
        exit 1
    fi
    echo "== 版本: $($BIN --version)"
    H=$(mktemp -d)
    trap 'rm -rf "$H"' RETURN
    mkdir -p "$H/.lyzbot"
    if [ -n "${LYZBOT_API_KEY:-}" ]; then
        # 从环境变量生成临时配置（不碰真实 ~/.lyzbot）
        cat > "$H/.lyzbot/config.toml" <<EOF
[model]
api_base = "${LYZBOT_API_BASE:-https://api.deepseek.com/v1}"
api_key = "${LYZBOT_API_KEY}"
model = "${LYZBOT_MODEL:-deepseek-flash}"
reasoning_effort = "${LYZBOT_REASONING_EFFORT:-low}"
EOF
        TEST_HOME="$H"
    elif [ -f "$HOME/.lyzbot/config.toml" ]; then
        TEST_HOME="$HOME"
    else
        echo "❌ 没有模型配置：设 LYZBOT_API_KEY（+ LYZBOT_MODEL/LYZBOT_API_BASE）或用 lyzbot init 写 ~/.lyzbot/config.toml" >&2
        exit 1
    fi
    echo "== 单发 chat 冒烟（HOME=$TEST_HOME）"
    HOME="$TEST_HOME" "$BIN" chat "请调用 terminal 工具执行 uname -a，然后用一句话告诉我内核版本。"
}

# 生成一份可移植的 harbor yaml：替换 job_name / jobs_dir，并去掉 environment: 块里的代理注入
# （那组 172.17.0.1:10810 是本机 docker0 代理中继，评测机器通常没有；去掉后容器直连）
portable_yaml() {
    local src="$1" dst="$2" job="$3" dir="$4"
    awk -v job="$job" -v dir="$dir" '
        /^job_name:/ { print "job_name: " job; next }
        /^jobs_dir:/ { print "jobs_dir: " dir; next }
        /^environment:/ { skip=1; next }
        skip && /^[^ ]/ { skip=0 }
        skip { next }
        { print }
    ' "$src" > "$dst"
}

cmd_terminal_bench() {
    local tag="${1:-eval}"
    command -v harbor >/dev/null || { echo "❌ 需要 harbor：pipx/uv 安装 harbor（见 bench/terminal-bench/README.md）" >&2; exit 1; }
    command -v docker >/dev/null || { echo "❌ 需要 Docker" >&2; exit 1; }
    if [ -z "${DEEPSEEK_API_KEY:-}" ] && [ -f "$HOME/.lyzbot/config.toml" ]; then
        DEEPSEEK_API_KEY=$(grep -E '^\s*api_key\s*=' "$HOME/.lyzbot/config.toml" | head -1 | sed -E 's/.*=\s*"?([^"]+)"?/\1/')
        export DEEPSEEK_API_KEY
    fi
    local tb="$ROOT/bench/terminal-bench"
    local out="$tb/tb2-lyzbot-results"
    local cfg; cfg=$(mktemp --suffix=.yaml)
    portable_yaml "$tb/round4.yaml" "$cfg" "tb2-lyzbot-ab-${tag}" "$out"
    echo "== harbor run: tb2-lyzbot-ab-${tag}（25 题 × deepseek-flash；yaml: $cfg）"
    ( cd "$tb" && PYTHONPATH="$tb" harbor run -c "$cfg" )
    python3 "$tb/analyze.py" "$out/tb2-lyzbot-ab-${tag}" --compare "$out/tb2-lyzbot-round4" | tee "$out/tb2-lyzbot-ab-${tag}/analyze.txt" || true
}

cmd_polyglot() {
    local yml="${1:-polyglot.yaml}"
    command -v harbor >/dev/null || { echo "❌ 需要 harbor" >&2; exit 1; }
    local tb="$ROOT/bench/terminal-bench"
    local cfg; cfg=$(mktemp --suffix=.yaml)
    portable_yaml "$tb/$yml" "$cfg" "polyglot-lyzbot-$RANDOM" "$tb/polyglot-results"
    echo "== harbor run: $yml（yaml: $cfg）"
    ( cd "$tb" && PYTHONPATH="$tb" harbor run -c "$cfg" )
}

case "${1:-help}" in
    ci) cmd_ci ;;
    smoke) cmd_smoke ;;
    terminal-bench) shift; cmd_terminal_bench "$@" ;;
    polyglot) shift; cmd_polyglot "$@" ;;
    all) cmd_ci; cmd_smoke ;;
    -h|--help|help|"") usage ;;
    *) echo "未知子命令: $1" >&2; usage; exit 2 ;;
esac
