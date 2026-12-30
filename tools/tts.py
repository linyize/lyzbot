#!/usr/bin/env python3
"""tts: 文字 → 语音文件（edge-tts 合成 → silk/amr 编码），供 send_voice 发语音用。
args: {"text": "...", "format": "silk"|"amr"（默认 silk）, "voice": "zh-CN-XiaoxiaoNeural"（可选）}
结果 text = 生成的音频绝对路径。
"""
import asyncio
import json
import os
import subprocess
import sys
import tempfile
import time
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import _paths
OUTDIR = os.path.join(_paths.data_dir(), "media", "tts")


def main():
    req = json.loads(sys.stdin.readline())
    args = req.get("args", {})
    text = (args.get("text") or "").strip()
    fmt = (args.get("format") or "silk").lower()
    voice = args.get("voice") or "zh-CN-XiaoxiaoNeural"
    if not text:
        return {"type": "result", "ok": False, "text": "text 不能为空"}
    if fmt not in ("silk", "amr"):
        return {"type": "result", "ok": False, "text": f"format 只支持 silk/amr: {fmt}"}
    os.makedirs(OUTDIR, exist_ok=True)
    ts = int(time.time() * 1000)
    mp3 = os.path.join(tempfile.gettempdir(), f"tts_{ts}.mp3")
    out = os.path.join(OUTDIR, f"tts_{ts}.{fmt}")
    try:
        import edge_tts

        async def synth():
            c = edge_tts.Communicate(text, voice)
            await c.save(mp3)

        asyncio.run(synth())
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"edge-tts 合成失败: {e}"}
    try:
        if fmt == "silk":
            pcm = os.path.join(tempfile.gettempdir(), f"tts_{ts}.pcm")
            subprocess.run(
                ["ffmpeg", "-y", "-v", "error", "-i", mp3, "-f", "s16le",
                 "-ar", "24000", "-ac", "1", pcm],
                check=True)
            import pilk
            # tencent=True：加 0x02 前缀的腾讯版 silk 头（QQ 语音消息要求，否则 40034002 格式不支持）
            pilk.SilkEncoder(pcm_rate=24000, silk_rate=24000).encode(pcm, out, tencent=True)
            os.remove(pcm)
        else:
            subprocess.run(
                ["ffmpeg", "-y", "-v", "error", "-i", mp3, "-ar", "8000", "-ac", "1", out],
                check=True)
    except Exception as e:
        return {"type": "result", "ok": False, "text": f"转码 {fmt} 失败: {e}"}
    finally:
        try:
            os.remove(mp3)
        except OSError:
            pass
    if not os.path.isfile(out) or os.path.getsize(out) == 0:
        return {"type": "result", "ok": False, "text": "生成的音频文件为空"}
    return {"type": "result", "ok": True, "text": out}


print(json.dumps(main(), ensure_ascii=False))
