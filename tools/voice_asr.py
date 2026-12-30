#!/usr/bin/env python3
"""voice_asr: 语音转文字。silk(v3)/amr/wav/mp3 等 → 16k wav → 本地 Qwen3-ASR(127.0.0.1:8090) 转写。

两种用法：
  - 工具协议（stdin 一行 JSONL，同其他 lyzbot 工具）: {"id":"x","args":{"path":"/abs/audio"}}
  - 命令行: python3 voice_asr.py /abs/audio  → 打印纯文本转写
"""
import base64  # noqa: F401
import json
import os
import shutil
import subprocess
import sys
import tempfile
import urllib.request
try:  # Windows 默认 locale（如 cp936）不是 UTF-8：强制标准流 UTF-8，保证 JSONL 协议中文正常
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    sys.stderr.reconfigure(encoding="utf-8")
except Exception:
    pass

ASR_URL = "http://127.0.0.1:8090/v1/audio/transcriptions"


def _parse(text: str) -> str:
    # 输出形如 "language Chinese<asr_text>识别文本" / "language None<asr_text>"
    if "<asr_text>" in text:
        text = text.split("<asr_text>", 1)[1]
    return text.replace("<|audio_bos|>", "").strip()


def _transcribe_wav(wav_bytes: bytes) -> str:
    boundary = "----lyzasr"

    def call(extra: dict) -> str:
        parts = b""
        for k, v in extra.items():
            parts += f"--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n".encode()
        parts += (f"--{boundary}\r\nContent-Disposition: form-data; "
                  "name=\"file\"; filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n").encode()
        parts += wav_bytes + f"\r\n--{boundary}--\r\n".encode()
        req = urllib.request.Request(
            ASR_URL, data=parts,
            headers={"Content-Type": f"multipart/form-data; boundary={boundary}"})
        r = json.loads(urllib.request.urlopen(req, timeout=180).read())
        return _parse(r.get("text", ""))

    # 自动检测语言；短/弱语音偶尔返回空（language None）→ 指定语言兜底
    for extra in ({}, {"language": "zh"}, {"language": "en"}):
        text = call(extra)
        if text:
            return text
    return "（未识别到语音内容，可能是噪音或无声）"


def transcribe(path: str) -> str:
    if not os.path.isfile(path):
        raise RuntimeError(f"文件不存在: {path}")
    if shutil.which("ffmpeg") is None:
        raise RuntimeError(
            "voice_asr 需要 ffmpeg 但未找到：请先安装 ffmpeg 并确保在 PATH 中"
            "（Windows 可用 winget install Gyan.FFmpeg；另转写还需本地 ASR 服务 127.0.0.1:8090）"
        )
    with open(path, "rb") as f:
        head = f.read(16)
    tmpdir = tempfile.mkdtemp(prefix="lyz_asr_")
    wav = os.path.join(tmpdir, "a.wav")
    try:
        if b"#!SILK_V3" in head or b"#!SILK" in head:
            # QQ 语音是 SILK V3（可能带 1 字节 0x02 前缀）→ pilk 解出 24k PCM → ffmpeg 16k wav
            pcm = os.path.join(tmpdir, "a.pcm")
            try:
                import pilk
            except ImportError as e:
                raise RuntimeError(f"QQ/微信 SILK 语音需要 Python 包 pilk 但未安装：pip install pilk（{e}）")
            pilk.decode(path, pcm, pcm_rate=24000)
            subprocess.run(
                ["ffmpeg", "-y", "-v", "error", "-f", "s16le", "-ar", "24000", "-ac", "1",
                 "-i", pcm, "-ar", "16000", "-ac", "1", wav],
                check=True,
            )
        else:
            subprocess.run(
                ["ffmpeg", "-y", "-v", "error", "-i", path, "-ar", "16000", "-ac", "1", wav],
                check=True,
            )
        return _transcribe_wav(open(wav, "rb").read())
    finally:
        for fn in os.listdir(tmpdir):
            try:
                os.remove(os.path.join(tmpdir, fn))
            except OSError:
                pass
        try:
            os.rmdir(tmpdir)
        except OSError:
            pass


def main():
    if len(sys.argv) > 1:
        # 命令行模式
        try:
            print(transcribe(sys.argv[1]))
        except Exception as e:
            print(f"ERROR: {e}", file=sys.stderr)
            sys.exit(1)
        return
    req = json.loads(sys.stdin.readline())
    path = (req.get("args", {}) or {}).get("path", "")
    try:
        text = transcribe(path)
        out = {"type": "result", "ok": True, "text": text or "（未识别出语音文字）"}
    except Exception as e:
        out = {"type": "result", "ok": False, "text": f"{e}"}
    print(json.dumps(out, ensure_ascii=False))


if __name__ == "__main__":
    main()
