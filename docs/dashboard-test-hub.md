# lyzbot dashboard 集群测试指南 —— 服务端（hub）

> 角色：**服务端 hub** = 跑 `lyzbot dashboard`（带 `--link-listen`）的那台机器，浏览器开它的 Web UI，通过链路看其它节点。
> 客户端节点按另一份指南 `dashboard-test-client.md` 部署。
> 全部节点（hub + 客户端）统一用 **lyzbot 0.7.6**（`lyzbot update --yes`；`lyzbot --version` 核实）。0.7.5/0.7.6 修了配置档页签、MFA 跨 profile 401/429、线程泄漏等，低于 0.7.6 不等价。

---

## 1. 前置条件

| 项 | 要求 |
|---|---|
| 版本 | 0.7.6：`lyzbot --version` 显示 `lyzbot 0.7.6` |
| 端口 | 8788/tcp 对客户端节点可达（TLS 长连接，无需公网也行，同一内网亦可）；8787 只管回环，浏览器用 ssh 隧道或 nginx 访问 |
| token | 两端同一个 `cluster_token`（≥16 字符）；hub 自己还有 `~/.lyzbot/dashboard_token`（本机 UI 登录用，两者不是一回事） |
| 磁盘 | 无特殊要求；先确认 `df -h` 有余量 |

---

## 2. 部署 hub（一次做完）

### 2.1 生成 cluster_token + 写 nodes.toml

```bash
TOKEN=$(openssl rand -hex 16); echo "$TOKEN"        # 记下来，客户端要用同一个
mkdir -p ~/.lyzbot
printf 'cluster_token = "%s"\n' "$TOKEN" > ~/.lyzbot/nodes.toml
chmod 600 ~/.lyzbot/nodes.toml
```

### 2.2 启动（先试跑，记下证书指纹）

```bash
lyzbot dashboard --bind 127.0.0.1:8787 --all --allow-write \
                 --link-listen 0.0.0.0:8788
```

启动输出里有：

```
link 监听 0.0.0.0:8788（TLS1.3，自签 + 指纹固定）
  证书指纹 SHA-256: <64位 hex>   ← 发给客户端做 --link-pin
dashboard: http://127.0.0.1:8787/?t=<token>
```

- `--all`：**必须**（否则看不了其它 profile，远端节点的 profile 列表也要求对端同样带 `--all`）
- `--allow-write`：只有测「写操作」才需要；只读测试可不加
- 指纹来自 `~/.lyzbot/link_cert.pem`，别删（删了指纹就变，所有客户端要重新配 `--link-pin`）
- 防火墙/安全组只放行 **8788/tcp**

### 2.3 systemd 常驻（可选，试跑 OK 后再做）

```bash
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/lyzbot-hub.service <<'EOF'
[Unit]
Description=lyzbot dashboard hub (dashboard + link-listen)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/lyzbot dashboard --bind 127.0.0.1:8787 --all --allow-write --link-listen 0.0.0.0:8788
Restart=always
RestartSec=3

[Install]
WantedBy=default.target
EOF
loginctl enable-linger $USER
systemctl --user daemon-reload
systemctl --user enable --now lyzbot-hub
journalctl --user -u lyzbot-hub -n 20 --no-pager | grep -E "指纹|链接|link"
```

> 这台机器上原有的 QQ/企微/微信 lyzbot 服务是各自的 unit，互不影响。

### 2.4 MFA（测登录相关才需要）

```bash
lyzbot totp init        # 生成 TOTP 密钥，二维码/secret 用验证器 App 录入
```

- 有 TOTP 密钥后，`/?t=<token>` 会先进 `/mfa` 页要 6 位码；**写操作**每个 POST 还要带 `X-TOTP: <6位>`
- 不测 MFA 就别 init；已 init 想清掉：`lyzbot totp init --force` 重设，或删 `~/.lyzbot/dashboard_totp.secret*`（谨慎）
- 浏览器登录：`http://127.0.0.1:8787/?t=$(cat ~/.lyzbot/dashboard_token)`（远端用 `ssh -L 8787:127.0.0.1:8787 hub` 转过来）

---

## 3. hub 自检（先全过，再做功能测试）

```bash
TOK=$(cat ~/.lyzbot/dashboard_token)
# ① 本机 API 活着
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/status | head -c 300; echo
# ② 节点列表：应有 local + 各客户端节点（link:true, id, name, host, peer）
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/nodes
# ③ 取某个客户端节点 id 后（下面用 <ID> 代指；要完整 16 位 id，短前缀 404；唯一别名也行）
curl -s -H "Authorization: Bearer $TOK" "http://127.0.0.1:8787/api/status?node=<ID>" | head -c 300; echo
# ④ SSE 长连接（只支持本机节点；远端节点是只读拉取，不做长连接）：应持续输出 data: 帧 / : ping，不断开（Ctrl-C 退出）
curl -N -s -H "Authorization: Bearer $TOK" "http://127.0.0.1:8787/api/events" | head -5
```

---

## 4. 功能测试清单（逐项勾，结果写进 §5 报告）

### A. 连接与节点（链路正常性）
| # | 检查项 | 预期 |
|---|---|---|
| A1 | 顶栏节点下拉出现所有客户端节点（别名 + 同名时附 id 前 6 位） | ✅ |
| A2 | 切到某客户端节点，概览页显示该节点的 model/通道/会话数/版本 | 数据是客户端的，不是 hub 的 |
| A3 | 客户端节点 `systemctl --user restart lyzbot-link` 几秒后 | 下拉里短暂消失→回来，其它节点不受影响 |
| A4 | `?node=` 用节点 id 与用唯一别名 | 都通（**id 要完整 16 位，短前缀 404**）；同名别名时返回 400 并给候选 |

### B. 各页签（本地 + 远程各看一遍）
| # | 页签 | 看什么 |
|---|---|---|
| B1 | 概览 | 运行状态卡片、环境信息、版本号、profile 选择器、实时状态指示 |
| B2 | 配置档（0.7.5 新）| 管理表**只列配了通道（qq/wecom/weixin）的 profile**；无「导出/导入/新建」按钮；行内 暂停/恢复、设为默认、说明、改名、删除；「各节点配置档」聚合表（只读，远程节点视图下管理表隐藏） |
| B3 | 会话 | 会话列表 + 点开看消息（**远程节点默认 403**，见 C3） |
| B4 | 用量 | token 用量按天/会话汇总 |
| B5 | 定时任务 | cron 列表；`--allow-write` 时可暂停/启用 |
| B6 | 记忆 | 查看记忆（远程默认 403）；可编辑（写操作要 6 位码） |
| B7 | 子代理 | 列表/状态 |
| B8 | 故障志 | incidents 列表 + 导出（导出文件能打开、JSON 合法） |
| B9 | 对话 | 选本机或远程节点会话收发消息（远程对话需要链路 + MFA） |
| B10 | 日志 | 本机日志（远程默认 403） |
| B11 | 设置 | 模型切换 / 供应商 / 技能与工具开关 / 服务重启 / doctor 自检 |

### C. 权限与安全（重要回归项）
| # | 检查项 | 预期 |
|---|---|---|
| C1 | 不带 token 访问任意 `/api/*` | 401 |
| C2 | 客户端上开 MFA（totp init）后（本地 hub 同样逻辑）：登录 `/?t=` 后切到**另一个 profile**（无 TOTP 密钥的）看实时状态 | **0.7.6 修复点**：实时状态一直在线（不再「重连中」）；反复切 profile / 刷新**不会**出现 429 |
| C3 | 远程节点看「会话消息 / 记忆 / 日志」 | 默认 **403**；要 200 需**两端都开**：客户端 `serve --cluster-share-content` **且** hub 自己也带 `--cluster-share-content`（hub 用集群 token 查 `?node=` 时 hub 本机入口也按自己的 `--cluster-share-content` 拦敏感端点）——或 hub 用本机 `dashboard_token` 查（own_ok 跳过 hub 门禁，客户端侧仍需 share） |
| C4 | 远程节点写操作（暂停/恢复/改记忆/cron 开关/配置档管理） | 恒 **403/拒绝**（跨节点只读） |
| C5 | 客户端节点开 `--all` 与否 | 开 → hub 能看到它的多 profile；不开 → 远端 profile 选择器只有 default |
| C6 | 手动 POST（写操作）不带 `X-Requested-With: lyzbot-dashboard` | 被拒（CSRF 保护）；带则通过（`--allow-write` 时） |
| C7 | 日志脱敏 | 日志页/响应里不出现 `dashboard_token` 明文 |

### D. 稳定性
| # | 检查项 | 预期 |
|---|---|---|
| D1 | 挂机 30 分钟：SSE 不中断、页面实时状态常绿 | 无断线 |
| D2 | 快速连点页签 / 快速切节点 | 无 429、无报错横幅 |
| D3 | hub 重启 `systemctl --user restart lyzbot-hub` | 客户端自动重连（客户端日志 `link 已连上 hub`），无需重配 |

---

## 5. 测试报告（每个节点交一份，合并后发我）

在 hub 上执行收集，存到 `~/lyzbot-dashboard-test-<日期>-hub/`：

```bash
D=~/lyzbot-dashboard-test-$(date +%m%d)-hub; mkdir -p $D
TOK=$(cat ~/.lyzbot/dashboard_token)
lyzbot --version > $D/version.txt
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/status          > $D/status.json
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/nodes           > $D/nodes.json
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/incidents/export > $D/incidents.json
lyzbot lessons --days 2 --json > $D/lessons.json 2>&1 || true
journalctl --user -u lyzbot-hub --since "1 day ago" > $D/hub.log
cp ~/.lyzbot/audit.jsonl $D/audit.jsonl 2>/dev/null || true
# 截图：每个页签一张（本地节点 + 至少一个远程节点），放 $D/shots/
```

报告正文（写成 `$D/REPORT.md`，就按上面表格编号列）：

```
# dashboard 集群测试报告 — hub（节点名：____，版本：____，日期：____）
客户端节点：____、____、____
结论：通过 __ / 未过 __
| 编号 | 结果 ✅/❌ | 备注（现象/截图名/报错） |
...
失败项详情：
- 编号：复现步骤 / 实际 / 期望 / 相关日志行（贴 journal 原文）
```

**交付物**：`REPORT.md` + `version.txt`、`status.json`、`nodes.json`、`incidents.json`、`lessons.json`、`hub.log`、`audit.jsonl`、`shots/`。

---

## 6. 常见问题

| 现象 | 处理 |
|---|---|
| `--link-listen 需要 cluster_token` | `~/.lyzbot/nodes.toml` 顶层没 `cluster_token` 或没写 `--link-token` |
| 客户端一直连不上 | 8788 防火墙/安全组；`journalctl -u lyzbot-hub | grep link` 看有没有握手记录；`--link-pin` 是否过期 |
| 顶栏没节点下拉 | 没有客户端连上；或启动没带 `--link-listen` |
| 远程看会话/记忆/日志 403 | 正常（默认不共享敏感内容）；客户端加 `--cluster-share-content` 重启 |
| 远程对话发不了 | 远程对话要 link 节点（nodes.toml 的 HTTP 节点不行）；且 hub 需过 MFA |
| 登录后一直「实时：重连中」 | 先确认两端 ≥0.7.6；旧版是已知 bug（MFA 门禁按 profile 目录判定 → 401/429 风暴）|
| 出现 429 | 等待 60s；看 `audit.jsonl` 里 `login_fail`/`login_blocked`；0.7.6 起会话 cookie 被拒不再计数 |
| `?node=<别名>` 400 节点别名重复 | 改用报错里的节点 id |
| 页面打不开（绑定拒绝） | `--bind` 只绑 127.0.0.1，浏览器经 ssh -L 或 nginx |

> 版本不够就 `lyzbot update --yes` 再 restart unit；升级重启只认 `lyzbot-*.service` 与 `lyzbot.service`（0.7.7 起）。
