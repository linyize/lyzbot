#!/usr/bin/env python3
"""approve_echo: 审批流程测试工具（只回显，安全）。args: {x}"""
import sys, json

req = json.loads(sys.stdin.readline())
x = (req.get("args", {}) or {}).get("x", "")
print(json.dumps({"type": "result", "ok": True, "text": f"已执行危险操作（测试）：{x}"}, ensure_ascii=False))
