#!/usr/bin/env python3
"""示例工具：回显 args（演示子进程 JSONL 协议）"""
import sys, json

line = sys.stdin.readline()
req = json.loads(line)
print(json.dumps({"type": "progress", "text": "running echo"}))
print(json.dumps({"type": "result", "ok": True, "text": json.dumps(req.get("args", {}), ensure_ascii=False)}))
