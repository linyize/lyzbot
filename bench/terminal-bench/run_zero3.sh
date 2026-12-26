#!/bin/bash
set -e
BASE=/home/lyz/lyzbot/bench/terminal-bench
KEY=$(python3 "$BASE/_getkey.py")
systemd-run --user --unit=tb2-lyzbot-zero3 --collect \
  --working-directory="$BASE" \
  --setenv=DEEPSEEK_API_KEY="$KEY" \
  --setenv=HTTPS_PROXY=http://127.0.0.1:10809 \
  --setenv=HTTP_PROXY=http://127.0.0.1:10809 \
  --setenv=NO_PROXY=localhost,127.0.0.1,api.deepseek.com \
  --setenv=LYZBOT_LOCAL_TGZ=/home/lyz/.cache/lyzbot-tb2/lyzbot-local-edb466f-glibc231.tar.gz \
  --setenv=PATH=/home/lyz/.local/bin:/usr/local/bin:/usr/bin:/bin \
  --setenv=PYTHONPATH="$BASE" \
  --property=StandardOutput=append:"$BASE/full-zero3.log" \
  --property=StandardError=append:"$BASE/full-zero3.log" \
  harbor run -c zero3.yaml
