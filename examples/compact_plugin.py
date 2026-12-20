#!/usr/bin/env python3
"""lyzbot 常驻压缩插件示例：分块摘要 + 合并（自定义压缩策略）

安装（启用）：
  mkdir -p ~/.lyzbot/hooks/compact
  ln -s ~/lyzbot/examples/compact_plugin.py ~/.lyzbot/hooks/compact/chunked.py
  # 企微 profile：mkdir -p ~/.lyzbot/profiles/wecom/hooks/compact && 同上路径
删除该文件即恢复内置单次摘要（无需重启，下次压缩即生效）。
也可放进插件包：~/.lyzbot/plugins/<name>/hooks/compact/<file>。

协议（stdin 每行一个 JSON 请求 → stdout JSONL 响应）：
  请求: {"session","transcript","prev_summary","hook_extra","budget","keep_recent","upto"}
  响应: {"type":"progress","text":...} 若干，最后 {"type":"result","ok":true,"text":"<摘要>"}
  ok:false / 崩溃 / 超时(120s) → lyzbot 自动回退内置单次 LLM 摘要。

策略：长对话先按 ~3500 字切成若干块分别摘要（最多 6 块），再合并成最终摘要，
避免单次请求塞不下/注意力涣散；模型沿用本 profile 的 [model] 配置。
"""
import json
import os
import sys
import urllib.request

try:
    import tomllib
except ImportError:  # py<3.11
    tomllib = None

DATA_DIR = os.environ.get("LYZBOT_DATA_DIR") or os.path.expanduser("~/.lyzbot")


def load_model_cfg():
    p = os.path.join(DATA_DIR, "config.toml")
    with open(p, "rb") as f:
        cfg = tomllib.load(f)
    m = cfg.get("model", {})
    return m["api_base"].rstrip("/"), m["api_key"], m.get("model", "deepseek-flash")


def ask(api_base, api_key, model, sys_prompt, user_text, max_tokens=600):
    body = json.dumps(
        {
            "model": model,
            "messages": [
                {"role": "system", "content": sys_prompt},
                {"role": "user", "content": user_text},
            ],
            "max_tokens": max_tokens,
            "temperature": 0.2,
        }
    ).encode()
    req = urllib.request.Request(
        api_base + "/chat/completions",
        data=body,
        headers={
            "Content-Type": "application/json",
            "Authorization": "Bearer " + api_key,
        },
    )
    with urllib.request.urlopen(req, timeout=90) as r:
        d = json.load(r)
    return (d["choices"][0]["message"].get("content") or "").strip()


def chunks(text, size=3500, max_n=6):
    # 按行边界切块，超长单行硬切
    out = []
    cur = ""
    for line in text.splitlines():
        while len(line) > size:
            if cur:
                out.append(cur)
                cur = ""
            out.append(line[:size])
            line = line[size:]
        if len(cur) + len(line) + 1 > size and cur:
            out.append(cur)
            cur = ""
        cur += line + "\n"
    if cur.strip():
        out.append(cur)
    if len(out) > max_n:  # 超预算：后面的块并进最后一块
        out = out[: max_n - 1] + ["\n".join(out[max_n - 1 :])]
    return out


def main():
    api_base, api_key, model = load_model_cfg()
    sys_p = "你是对话摘要器，只输出摘要正文，不要客套。"
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            transcript = req.get("transcript", "")
            extra = req.get("hook_extra") or ""
            parts = chunks(transcript)
            print(
                json.dumps({"type": "progress", "text": f"分 {len(parts)} 块摘要"}),
                flush=True,
            )
            pieces = []
            for i, c in enumerate(parts):
                print(
                    json.dumps({"type": "progress", "text": f"块 {i+1}/{len(parts)}"}),
                    flush=True,
                )
                pieces.append(ask(api_base, api_key, model, sys_p, c))
            if len(pieces) == 1:
                final = pieces[0]
            else:
                merged = "\n\n".join(f"[段{i+1}] {t}" for i, t in enumerate(pieces))
                final = ask(
                    api_base,
                    api_key,
                    model,
                    sys_p,
                    "把下面这些分段摘要合并成一份不超过 400 字的最终摘要，保留事实、结论、待办和关键数据：\n\n"
                    + merged
                    + ("\n\n" + extra if extra else ""),
                    max_tokens=800,
                )
            print(
                json.dumps({"type": "result", "ok": True, "text": final}, ensure_ascii=False),
                flush=True,
            )
        except Exception as e:  # 任何错误 → 交回内置摘要
            print(
                json.dumps({"type": "result", "ok": False, "text": str(e)}, ensure_ascii=False),
                flush=True,
            )


if __name__ == "__main__":
    main()
