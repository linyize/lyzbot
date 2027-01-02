# lyzbot dashboard 集群测试指南 —— 客户端节点

> 角色：**客户端节点** = 内网机器，跑 `lyzbot serve --link-to <hub>:8788`（出站 TLS 长连接主动连 hub，不需要公网 IP、不开入站端口）。
> 服务端 hub 按另一份指南 `dashboard-test-hub.md` 部署；hub 会在浏览器里查看本节点的数据。
> 全部节点统一用 **lyzbot 0.7.6**（`lyzbot update --yes`；`lyzbot --version` 核实）。

---

## 1. 前置条件（向 hub 要三样东西）

| 项 | 说明 |
|---|---|
| hub 地址 | `<hub-ip或域名>:8788`（若走 nginx 可能是 443/8443，按 hub 给的） |
| cluster_token | 与 hub `nodes.toml` 顶层 `cluster_token` 同一个（≥16 字符） |
| hub 证书指纹 | hub 启动时打印的 `证书指纹 SHA-256: <64位 hex>`（`--link-pin` 用；不给就 TOFU 首次记住并写 `~/.lyzbot/link_pin.txt`，但建议显式给） |
| 版本 | 0.7.6：`lyzbot --version` |

不需要改 hub 的入站设置；本机只要**能出站访问 hub:8788**。

---

## 2. 部署（一次做完）

### 2.1 试跑

```bash
lyzbot serve --link-to <hub-ip或域名>:8788 \
             --link-name <本节点别名> \
             --link-token <cluster_token> \
             --link-pin <hub的SHA-256指纹>
```

- `--link-name`：别名，`[A-Za-z0-9_-]{1,32}`，**不能叫 `local`/`hub`**，可重复（真正身份是自动生成的节点 id，存 `~/.lyzbot/link_node_id`）
- 成功日志：`link 已连上 hub`（或 hub 侧 `link 节点已连接: id=… 别名=…`）
- 同时会起本机的只读 HTTP API（默认 `127.0.0.1:8787`，仅回环）；断线自动重连（1s 起指数退避，封顶 30s）

**按需加的参数**：
| 参数 | 作用 | 测试建议 |
|---|---|---|
| `--all` | 让 hub 能看到本节点所有 profile | 需要测多 profile 时加 |
| `--cluster-share-content` | 允许 hub 看 聊天正文(/api/sessions/<k>/messages)、记忆、日志 | 测「敏感端点共享」时才加；默认不开 |

> 想在本机也看 dashboard UI：把 `serve` 换成 `lyzbot dashboard --link-to ... --link-name ... --link-token ... --link-pin ...`（顶栏节点下拉会出现 `hub`）。

### 2.2 systemd 常驻（试跑 OK 后）

```bash
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/lyzbot-link.service <<'EOF'
[Unit]
Description=lyzbot cluster node (serve + link-to hub)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/lyzbot serve \
  --link-to HUB_IP:8788 \
  --link-name NODE_NAME \
  --link-token CLUSTER_TOKEN_HERE \
  --link-pin CERT_FINGERPRINT_HERE
Restart=always
RestartSec=3

[Install]
WantedBy=default.target
EOF
loginctl enable-linger $USER
systemctl --user daemon-reload
systemctl --user enable --now lyzbot-link
journalctl --user -u lyzbot-link -n 20 --no-pager | grep -i link
```

> 本机原有 QQ/企微/微信 的 lyzbot 服务互不影响（各自 unit）；`lyzbot-link` 是独立进程。

---

## 3. 客户端自检

```bash
# ① 进程活着 + 链路日志无报错
systemctl --user is-active lyzbot-link; journalctl --user -u lyzbot-link -n 20 --no-pager | tail -5
# ② 本机 serve API 活着（本机 dashboard_token 是本节点的，不是 hub 的）
TOK=$(cat ~/.lyzbot/dashboard_token)
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/status | head -c 300; echo
# ③ 反向看 hub（链路双向）：应返回 hub 的 /api/status
curl -s -H "Authorization: Bearer $TOK" "http://127.0.0.1:8787/api/status?node=hub" | head -c 300; echo
# ④ 本机节点表（含 hub）
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/nodes
```

---

## 4. 测试清单（逐项勾，写进 §5 报告）

> 本轮主要从 **hub 的页面**验（hub 那边操作，本节点配合）；本节点这边的检查项如下：

### A. 链路
| # | 检查项 | 预期 |
|---|---|---|
| A1 | 启动 `serve --link-to ...` | 日志 `link 已连上 hub`，几秒内 hub `/api/nodes` 出现本节点（`link:true`、id、别名、host、peer） |
| A2 | `journalctl` 看链路日志 | 无 `TLS 握手失败` / `token 不匹配` / 反复重连 |
| A3 | `kill -9` 本进程或 `systemctl restart lyzbot-link` | 自动重连成功（日志重新出现 `连上 hub`）；hub 侧短暂掉线后自动恢复 |
| A4 | hub 重启后 | 本节点自动重连，无需手工操作 |
| A5 | `--link-name` 改成和别的节点**同名** | 两个都能在线；hub 用 id 区分（别名撞车时 hub 会 400 给候选 id） |

### B. 被 hub 看到的内容（由 hub 操作，本节点看结果）
| # | 检查项 | 预期 |
|---|---|---|
| B1 | hub 切到本节点看概览/用量/会话列表/cron/子代理/技能/工具/环境/故障志 | 数据是**本节点的**，都能看到 |
| B2 | 本节点**不开** `--cluster-share-content` 时，hub 看 会话消息/记忆/日志 | 403（默认安全设置） |
| B3 | 本节点开 `--cluster-share-content` 重启后 | 本机直连（集群 token）应 200；**经 hub** 看还要 hub 也带 `--cluster-share-content`（否则 403 是 hub 本机门禁拦的，与本节点无关）；hub 用本机 dashboard_token 查则不受 hub 门禁限制 |
| B4 | 本节点**不开** `--all` 时，hub 看本节点 profile 列表 | 只有 default（或仅当前 profile） |
| B5 | 本节点开 `--all` 时 | hub 能看到本节点多个 profile（仅带通道的） |
| B6 | hub 对本节点做写操作（暂停/恢复/cron 开关/改记忆/配置档管理） | 恒拒绝/403（跨节点只读） |
| B7 | hub 远程对话（选本节点会话发消息） | 能通过链路收发（需 hub 过 MFA）；回复正常 |

### C. 安全
| # | 检查项 | 预期 |
|---|---|---|
| C1 | 不带 token 访问本机 `/api/*` | 401 |
| C2 | 本机 `serve` 无 Web UI（`GET /`） | 404（UI 只在 hub/dashboard 角色有） |
| C3 | 本节点日志/响应里不回显 `dashboard_token` | ✅ |
| C4 | `~/.lyzbot/link_node_id`、`link_pin.txt`、`nodes.toml` 权限 | 0600 |

### D. 稳定性
| # | 检查项 | 预期 |
|---|---|---|
| D1 | 挂机 30 分钟不操作 | 链路不断；`journalctl` 无重连风暴 |
| D2 | 网络抖动模拟（`iptables`/断网几秒） | 自动重连成功 |
| D3 | 本节点跑着 QQ/企微/微信服务的情况下测 | 链路进程不干扰通道服务 |

---

## 5. 测试报告（每个节点交一份，合并后发我）

在本节点上收集（与 hub 的报告合并）：

```bash
D=~/lyzbot-dashboard-test-$(date +%m%d)-<别名>; mkdir -p $D
TOK=$(cat ~/.lyzbot/dashboard_token)
lyzbot --version > $D/version.txt
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/status > $D/status.json
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/nodes  > $D/nodes.json
lyzbot incidents --days 2 --json > $D/incidents.json 2>&1 || true
journalctl --user -u lyzbot-link --since "1 day ago" > $D/link.log
# 视情况：改 --cluster-share-content / --all 前后各抓一份 /api/status?node=hub 做对照
```

报告正文（`$D/REPORT.md`）：

```
# dashboard 集群测试报告 — 客户端（别名：____，主机：____，版本：____，日期：____）
hub：____
结论：通过 __ / 未过 __
| 编号 | 结果 ✅/❌ | 备注（现象/日志原文） |
...
失败项详情：
- 编号：复现步骤 / 实际 / 期望 / 相关日志行
```

**交付物**：`REPORT.md` + `version.txt`、`status.json`、`nodes.json`、`incidents.json`、`link.log`；如需截图（本机若起了 dashboard UI）放 `shots/`。

---

## 6. 常见问题

| 现象 | 处理 |
|---|---|
| `connect timeout / 连接失败` | 8788 没放行 / 地址写错；`nc -vz <hub> 8788` 测通 |
| `TLS 握手失败（证书指纹不匹配？）` | `--link-pin` 与 hub 打印的指纹不一致（或 hub 换过证书） |
| `hub 拒绝: token 不匹配` | `cluster_token` 两端不一致 |
| `?node=hub` 502 链路不可达 | 正在重连，等几秒 |
| hub 说看不到本节点 | 本节点日志是否 `连上 hub`；别名是否合法（不能 `local`/`hub`）；id 是否被别的机器复用（同 id 会被当成同一节点顶替） |
| hub 看本节点 403 | 正常默认；要开会话正文/记忆/日志就加 `--cluster-share-content` 重启 |
| 远程对话不能连 | 只有 link 节点能对话；确认 hub 已过 MFA |
| 想把本机也当 hub 用 | 换成 `lyzbot dashboard --link-to ...`（客户端+服务端一体），不是 `serve` |
