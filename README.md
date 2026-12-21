# lyzbot

低资源占用、高性能的 Rust agent harness —— 11MB 单二进制、空闲 ≈15MB；QQ + 企业微信 + 个人微信（ClawBot 官方通道）三通道，工具走子进程 JSONL 协议。
安装：Linux 见 [INSTALL.md](INSTALL.md)，Windows 原生见 [INSTALL-windows.md](INSTALL-windows.md)。

## 特性（当前）

- `lyzbot qq`：常驻 QQ 通道（QQ 开放平台 Bot API：WebSocket 事件 + REST 发消息）
- `lyzbot wecom`：常驻企业微信「智能机器人」长连接通道（WebSocket）
- `lyzbot weixin`：常驻个人微信 ClawBot 官方通道（腾讯 iLink Bot API：扫码登录 + HTTP 长轮询收发，支持文本/图片/文件/视频与 CDN 媒体加解密）；`lyzbot weixin login` 扫码绑定
- `lyzbot chat <prompt>`：本地调试对话
- agent loop：上下文 → 模型（OpenAI 兼容 `/chat/completions`，**SSE 流式** + tool_calls delta 累积）→ 执行 tool_calls → 回灌 → 回答
- **上下文压缩**：历史超过 `context_budget`（默认 24000 字符≈token）时，把较旧消息压成摘要存 `summaries` 表（保留最近 `keep_recent` 条，默认 12），后续只发「摘要 + 摘要之后的原话」
- 工具 = `~/.lyzbot/tools/*.json` 描述的任意可执行程序（子进程 JSONL 协议，语言无关）
- SQLite（`~/.lyzbot/lyzbot.db`）存会话 / 摘要 / 记忆 / cron 表
- `lyzbot memory` / `lyzbot remember <text>`：跨会话记忆

## 工具协议（子进程 JSONL）

`~/.lyzbot/tools/<name>.json`：

```json
{
  "name": "sra_lookup",
  "description": "查询 SRA run 信息",
  "input_schema": {"type": "object", "properties": {"run": {"type": "string"}}, "required": ["run"]},
  "command": ["python3", "/path/to/sra_lookup.py"]
}
```

协议：stdin 一行 `{"id":"<call_id>","args":{...}}`；stdout 若干行
`{"type":"progress","text":"..."}`，最后一行 `{"type":"result","ok":true,"text":"..."}`。
超时 300s，超时/失败即向模型回 `ERROR: ...`。

## 配置 `~/.lyzbot/config.toml`

```toml
[model]
api_base = "https://api.deepseek.com/v1"
api_key  = "sk-..."
model    = "deepseek-chat"

[qq]
app_id = "..."
client_secret = "..."
```

## 路线图

- M1 ✅ 骨架：core loop + QQ 通道 + 子进程工具协议 + SQLite 会话
- M2 skills 按需加载 / 记忆注入策略 / 上下文压缩
- M3 cron 定时推送 / 危险工具审批
- M4 子代理并行编排

## License

[MIT + NO CLAUDE License (MITNC-1.0)](./LICENSE)（`LicenseRef-MITNC-1.0`）：
MIT 式宽松条款，适用于所有人——Anthropic, PBC 及其关联方除外。
注意这属于「source-available」而非 OSI 认可的开源许可（OSI 定义第 5 条禁止歧视特定团体）。
