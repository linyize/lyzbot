#!/usr/bin/env python3
"""最小 MCP stdio server（测试用）：initialize / tools/list / tools/call(echo)。"""
import sys, json

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        req = json.loads(line)
    except Exception:
        continue
    m = req.get("method")
    rid = req.get("id")
    if m == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "mock-mcp", "version": "0.1"}}}
        print(json.dumps(resp), flush=True)
    elif m == "notifications/initialized":
        pass
    elif m == "tools/list":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"tools": [
            {"name": "echo", "description": "回显文本（测试用）",
             "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
            {"name": "fail", "description": "总是报错（测试用）",
             "inputSchema": {"type": "object", "properties": {}}},
        ]}}
        print(json.dumps(resp), flush=True)
    elif m == "tools/call":
        p = req.get("params") or {}
        name = p.get("name")
        args = p.get("arguments") or {}
        if name == "echo":
            resp = {"jsonrpc": "2.0", "id": rid, "result": {
                "content": [{"type": "text", "text": "ECHO: " + str(args.get("text", ""))}]}}
        else:
            resp = {"jsonrpc": "2.0", "id": rid, "result": {
                "content": [{"type": "text", "text": "工具执行失败示例"}], "isError": True}}
        print(json.dumps(resp), flush=True)
    elif rid is not None:
        print(json.dumps({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "method not found"}}), flush=True)
