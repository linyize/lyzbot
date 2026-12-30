#!/usr/bin/env python3
"""vision_analyze: 用多模态模型分析一张图片（本地文件或 http(s) URL）。
args: {"image": "/abs/img.png 或 https://...", "question": "要问的问题（可省略）"}
走 ~/.lyzbot/config.toml 的 [model] 端点（当前模型支持图像输入）。
"""
import base64
import json
import os
import sys
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import _toml as tomllib  # 3.11+ 走标准库，老版本走内置迷你解析器
import urllib.request

EXT_MIME = {".png": "image/png", ".jpg": "image/jpeg", ".jpeg": "image/jpeg",
            ".gif": "image/gif", ".webp": "image/webp"}


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    img = (args.get("image") or "").strip()
    q = (args.get("question") or "请详细描述这张图片的内容。").strip()
    if not img:
        return {"type": "result", "ok": False, "text": "image 不能为空"}
    if img.startswith("http://") or img.startswith("https://"):
        url = img
    else:
        if not os.path.isfile(img):
            return {"type": "result", "ok": False, "text": f"文件不存在: {img}"}
        ext = os.path.splitext(img)[1].lower()
        mime = EXT_MIME.get(ext)
        if not mime:
            return {"type": "result", "ok": False,
                    "text": f"不支持的图片类型 {ext}（支持 png/jpg/jpeg/gif/webp）"}
        size = os.path.getsize(img)
        if size > 8 * 1024 * 1024:
            return {"type": "result", "ok": False, "text": f"图片太大（{size} 字节 > 8MB），请先压缩"}
        b64 = base64.b64encode(open(img, "rb").read()).decode()
        url = f"data:{mime};base64,{b64}"
    try:
        sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
        import _paths
        cfg = tomllib.load(open(_paths.config_path(), "rb"))["model"]
        body = {
            "model": cfg["model"],
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": q},
                {"type": "image_url", "image_url": {"url": url}},
            ]}],
            "max_tokens": 2048,
        }
        rq = urllib.request.Request(
            cfg["api_base"].rstrip("/") + "/chat/completions",
            data=json.dumps(body).encode(),
            headers={"Content-Type": "application/json",
                     "Authorization": "Bearer " + cfg["api_key"]})
        r = json.loads(urllib.request.urlopen(rq, timeout=180).read())
        msg = r["choices"][0]["message"]
        text = (msg.get("content") or "").strip()
        if not text:
            rc = (msg.get("reasoning_content") or "").strip()
            text = f"（模型未给最终答复，仅有思考内容）\n{rc}"
        return {"type": "result", "ok": True, "text": text or "（模型无输出）"}
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"vision_analyze 失败: {e}"}


print(json.dumps(main(), ensure_ascii=False))
