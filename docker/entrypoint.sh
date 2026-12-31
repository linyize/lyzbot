#!/bin/sh
# lyzbot 容器入口：首次运行初始化数据目录（默认工具 + 由环境变量生成 config.toml），然后 exec lyzbot "$@"
set -e

DATA="${LYZBOT_HOME:-$HOME/.lyzbot}"
mkdir -p "$DATA/tools"

# 安装镜像自带的工具模板（.py + .json 同目录；{PYTHON}/{LYZBOT_TOOLS} 占位符在加载时展开）
if [ -d /opt/lyzbot/tools ] && [ ! -f "$DATA/tools/.installed" ]; then
    cp /opt/lyzbot/tools/* "$DATA/tools/" 2>/dev/null || true
    touch "$DATA/tools/.installed"
fi

# 从环境变量生成 config.toml（已存在则不覆盖；LYZBOT_FORCE_CONFIG=1 强制重写）
if [ ! -f "$DATA/config.toml" ] || [ "${LYZBOT_FORCE_CONFIG:-0}" = "1" ]; then
    cat > "$DATA/config.toml" <<EOF
# 由 docker/entrypoint.sh 根据环境变量生成
[model]
api_base = "${LYZBOT_API_BASE:-https://api.deepseek.com/v1}"
api_key = "${LYZBOT_API_KEY:-sk-no-key}"
model = "${LYZBOT_MODEL:-deepseek-flash}"
reasoning_effort = "${LYZBOT_REASONING_EFFORT:-low}"
EOF
fi

exec lyzbot "$@"
