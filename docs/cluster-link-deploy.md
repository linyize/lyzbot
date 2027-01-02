# lyzbot 组网链路部署指南（服务节点 + 客户端节点）

> 适用：lyzbot **0.4.0+**（含 `--link-*` 的版本）。不需要 ssh 隧道、不需要 tailscale/frp，链路是 lyzbot 自建的 **TLS 1.3 加密长连接**（rustls + ring，自签证书 + 指纹固定）。
> 形态：**一台公网 hub（服务节点） + N 台内网客户端节点**。客户端主动出站连 hub（NAT 后可用），一条连接双向只读互看。
> 全链路**只读**：跨节点写操作一律不支持；聊天正文/记忆/日志默认不开放（见 §6）。

---

## 0. 拓扑

```
                        公网 hub（有公网 IP 的机器）
            ┌──────────────────────────────────────────────┐
            │  lyzbot serve                                │
            │    --bind 127.0.0.1:8787   (只读 HTTP API)   │
            │    --link-listen 0.0.0.0:8788 (TLS 长连接口) │
            │  数据: ~/.lyzbot/nodes.toml: cluster_token   │
            └───────▲──────────────▲──────────────▲────────┘
                    │ TLS 出站     │              │
        ┌───────────┴──┐   ┌───────┴──────┐  ┌────┴─────────┐
        │ 内网节点 home │   │ 内网节点 lab │  │ …（N 个都行） │
        │ serve        │   │ serve        │  │               │
        │ --link-to    │   │ --link-to    │  │               │
        │ --link-name  │   │ --link-name  │  │               │
        │（别名，可重复）│   │（身份=自动id）│  │               │
        └──────────────┘   └──────────────┘  └───────────────┘
```

- 方向固定：**客户端出站 → hub**（客户端不需要公网可达、不需要开任何入站端口）
- 认证：`cluster_token`（两端必须一致）
- 指纹：客户端用 `--link-pin` 固定 hub 证书 SHA-256；不给则 TOFU 首次记住

---

## 1. 前置条件

| 项 | hub（公网） | 客户端（内网） |
|---|---|---|
| 网络 | 有公网 IP / 能被人连到 8788 端口 | 能出站访问 hub:8788 即可 |
| 二进制 | lyzbot 0.4.0+ | 同左 |
| 端口 | 打开 **8788/tcp**（若不需要跨机看，8787 不用对外） | 无 |
| 数据 | `~/.lyzbot/`（默认 profile） | 同左 |

版本核对：`lyzbot --version`；`lyzbot serve --help | grep link` 应能看到 `--link-listen/--link-to/...`。

---

## 2. 部署 hub（服务节点，公网机）

### 2.1 生成集群 token

```bash
openssl rand -hex 16      # 32 位 hex，记下来，两端都要用同一个
```

### 2.2 写 `~/.lyzbot/nodes.toml`

```bash
mkdir -p ~/.lyzbot
cat > ~/.lyzbot/nodes.toml <<'EOF'
cluster_token = "把上面生成的32位hex贴这里"
EOF
chmod 600 ~/.lyzbot/nodes.toml
```

> 顶层 `cluster_token` 就是链路鉴权 token（≥16 字符）。也可以不写文件，直接用 `--link-token <t>` 传，效果一样。

### 2.3 试跑一次，记下证书指纹

```bash
lyzbot serve --bind 127.0.0.1:8787 --link-listen 0.0.0.0:8788
```

启动输出里会有：

```
link 监听 0.0.0.0:8788（TLS1.3，自签 + 指纹固定）
  证书指纹 SHA-256: <64位 hex ← 客户端 --link-pin 用这个>
```

- 指纹来自 `~/.lyzbot/link_cert.pem`（首次启动自动生成，**0600**，私钥 `link_key.pem` 同权限）
- Ctrl-C 停掉，改写成 systemd 常驻 ↓

### 2.4 systemd 常驻（用户级）

```bash
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/lyzbot-hub.service <<'EOF'
[Unit]
Description=lyzbot cluster hub (serve + link-listen)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/lyzbot serve --bind 127.0.0.1:8787 --link-listen 0.0.0.0:8788
Restart=always
RestartSec=3

[Install]
WantedBy=default.target
EOF
loginctl enable-linger $USER          # 退出 ssh 也常驻
systemctl --user daemon-reload
systemctl --user enable --now lyzbot-hub
systemctl --user status lyzbot-hub --no-pager | head -12
journalctl --user -u lyzbot-hub -n 20 --no-pager   # 看指纹 & 启动信息
```

### 2.5 防火墙 / 安全组

只放行 **8788/tcp**（链路），其余（8787）只绑回环不要对外。

```bash
# ufw 示例
sudo ufw allow 8788/tcp
# 云服务器：在安全组里只允许 8788；如能限定来源 IP 更好
```

### 2.6 hub 侧快速验证（还在 hub 本机）

```bash
TOK=$(cat ~/.lyzbot/dashboard_token)                        # hub 本机 token
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/nodes
# 期望：{"nodes":[{"name":"local","local":true,...}],"cluster":true}
```

> dashboard_token 是 hub 自己的本机 API token（`ls ~/.lyzbot/dashboard_token`）；和 `cluster_token` 不是一回事。

---

## 3. 配置客户端节点（内网机）

### 3.1 一条命令试跑

```bash
lyzbot serve --link-to <hub公网IP或域名>:8788 \
             --link-name home \
             --link-token <和 hub 相同的 cluster_token> \
             --link-pin <hub 启动时打印的 SHA-256 指纹>
```

- `--link-name`：这个节点的**别名**（`[A-Za-z0-9_-]{1,32}`，不能叫 `local`/`hub`）——**别名可重复**，仅展示用
- 节点**唯一身份**是自动生成的 id（16 hex，首次启动写 `~/.lyzbot/link_node_id`，0600），不用手工指定；`?node=<id>` 随时可用（要**完整 16 位**，短前缀 404；见 §4「节点身份」）
- `--link-token`：不给就用客户端本机 `~/.lyzbot/nodes.toml` 的 `cluster_token`
- `--link-pin`：**强烈建议给**。不给则 TOFU：首次连上记住并写 `~/.lyzbot/link_pin.txt`（0600），之后自动校验
- 断线自动重连（1s 起指数退避，封顶 30s）
- 这个命令同时起本地只读 HTTP API（默认 `127.0.0.1:8787`，只绑回环）——也可以只当链路客户端

> 想在客户端本机看 dashboard UI：换成 `lyzbot dashboard --link-to ... --link-name ... --link-token ... --link-pin ...`
> （dashboard = 客户端+服务端一体，界面里节点下拉会出现 `hub`）

### 3.2 systemd 常驻（客户端）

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
  --link-name home \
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
journalctl --user -u lyzbot-link -n 10 --no-pager   # 看到 "link 已连上 hub"
```

（如果这台机已经在跑 QQ/企微/微信 的 lyzbot 服务，互不影响：那是各自的 unit，链路是独立进程。）

### 3.3 hub 侧验证节点上线

```bash
journalctl --user -u lyzbot-hub -n 20 --no-pager | grep link
#   "link 节点已连接: id=<16位hex> 别名=home（x.x.x.x:端口，host=主机名）"

curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/nodes
#   应出现 {"name":"home","link":true,"id":"<16位hex>","chain":"<同 id>",
#           "host":"主机名","peer":"x.x.x.x:端口","url":""}

curl -s -H "Authorization: Bearer $TOK" "http://127.0.0.1:8787/api/status?node=<id>"
#   应返回节点的 /api/status JSON（model/通道/会话数…）
#   ?node=home（别名）在别名唯一时也通；重名时返回 400 并列出候选 id
```

---

## 4. 日常使用

**hub 的 dashboard**：`lyzbot dashboard --bind 127.0.0.1:8787`（本机开浏览器），顶栏节点下拉出现各链路节点；或者 hub 一直用 `serve`（无 UI）也完全可以，用 curl / cluster 工具即可。

**cluster 工具（agent 用）**：hub 上装好 `cluster` 工具后：
- `action=check` → 全节点可达性巡检（✅/❌ + model/cron 概况）
- `action=status node=home` / `sessions node=home` / `usage node=home` …
- 就是普通 `?node=` 代理，链路节点与 nodes.toml 节点统一走同一入口

**反向看 hub**：客户端本机上 `curl -H "Authorization: Bearer <node自己的dashboard_token>" "http://127.0.0.1:8787/api/status?node=hub"` —— 一条链路双向。

**多跳**：`?node=home:lab`（home 自己也能看 lab 时才通；最多 3 跳）。

**节点身份：名称是别名（可重复），id 唯一**
- `--link-name` 只是**别名**，可重复、仅用于展示；真正的身份是**节点 id**（`[0-9a-f]{8,32}`，首次启用链路时自动生成并持久化在 `<data_dir>/link_node_id`，0600）
- 两个同名节点可以同时在线（不会互相顶替）；只有**同 id** 重连才会替换旧连接（日志 `link 同 id 节点重连替换: id=… 旧 … → 新 …`）
- **寻址**：`?node=<id>` 永远可用；`?node=<别名>` 仅在该别名下只有 1 个在线节点时命中；别名撞车返回 **400** 并列出候选（id/别名/host）：
  ```
  {"error":"节点别名重复: dup 有 2 个在线，请改用节点 id（?node=<id>）: 5381e3fa3011eb0a（别名 dup，host TY）, ff5a9c5ce204240e（…）"}
  ```
- `/api/nodes` 链路节点字段：`"id"`（唯一，同时作为 `"chain"` 供路由/下拉）、`"name"`（别名）、`"host"`（客户端主机名）、`"peer"`（对端 ip:port）；dashboard 下拉在同名时自动附 id 前 6 位（`dup · 5381e3`）
- hub 日志：`link 节点已连接: id=… 别名=…（peer，host=…）`;`断开`同格式

---

## 5. 运维手册

| 操作 | 命令/说明 |
|---|---|
| 看链路日志 | hub：`journalctl --user -u lyzbot-hub -f`；节点：`journalctl --user -u lyzbot-link -f`（连接/断开/拒绝原因） |
| 节点改名（换别名） | 改 `--link-name` 重启节点即可；别名可重复、不影响节点 id；同 id 重连才替换旧连接 |
| 换 token | 改 hub `nodes.toml` 的 `cluster_token`（或 `--link-token`）并重启 hub；**所有节点同步改 `--link-token` 重启**（不然 hello 被拒） |
| 换证书 | 删 hub `~/.lyzbot/link_cert.pem`+`link_key.pem` 重启 → 指纹变；各节点更新 `--link-pin`（或删 `~/.lyzbot/link_pin.txt` 重新 TOFU） |
| 节点掉线 | 自动重连；hub 侧 `/api/nodes` 里自动摘除该节点（日志 `link 节点已断开`） |
| TOFU 指纹存哪 | 客户端 `~/.lyzbot/link_pin.txt` |
| 停止 | `systemctl --user disable --now lyzbot-hub` / `lyzbot-link` |

---

## 6. 安全说明（默认值）

- 端口只开 8788（TLS），8787 只绑 127.0.0.1；纯明文的 HTTP 端口**不要**对外（绑定非回环会被 lyzbot 默认拒绝）
- TLS：TLS 1.3 自签证书；客户端固定指纹（防中间人）；握手后第一帧 hello 带 `cluster_token` 做常数时间校验
- **只读**：链路只允许只读白名单端点（status/sessions/usage/cron/memory/subagents/profiles/logs/skills/tools + sessions/<k>/messages）；写操作一律不支持
- **敏感端点默认 403**：聊天正文（messages）、记忆（memory）、日志（logs）对集群 token 一律拒绝；要开放就在**被看的那一端**启动参数加 `--cluster-share-content`（例如 hub 端 `serve --link-listen ... --cluster-share-content`，或节点端 `serve --link-to ... --cluster-share-content`）
- 建议：`cluster_token` 只发给可信机器；`nodes.toml`/`link_key.pem` 都要 `chmod 600`（加载时会提示权限过宽）

---

## 7. 故障排查

| 现象 | 原因/处理 |
|---|---|
| `--link-listen 需要 cluster_token` | hub 没配：写 `~/.lyzbot/nodes.toml` 顶层 `cluster_token` 或加 `--link-token` |
| 节点日志 `TLS 握手失败（证书指纹不匹配？）` | `--link-pin` 与 hub 打印的指纹不一致；或 hub 删过证书没同步 |
| 节点日志 `hub 拒绝: token 不匹配` | 两端 `cluster_token` 不一致 |
| 节点日志 `连接 ... 超时/失败` | 8788 端口没放行/安全组/防火墙；地址写错 |
| hub `/api/nodes` 里没有该节点 | 看节点日志是否连上；别名是否非法（不能 `local`/`hub`，`[A-Za-z0-9_-]{1,32}`）；节点 id 是否被拷贝复用（同 id 该视为同一节点，重连会顶替旧连接，日志 `同 id 节点重连替换`） |
| `?node=<别名>` 返回 400 `节点别名重复` | 同名节点多于 1 个：按报错里的候选改 `?node=<id>` |
| `?node=home` 返回 502 `链路不可达` | 链路刚断正在重连（日志可见）；等几秒重试 |
| `?node=home` 返回 403 敏感端点 | 默认不共享 messages/memory/logs；在被看端加 `--cluster-share-content` |
| `?node=home` 返回 404 未知节点 | hub 上没这条链路（还没连上/名字写错） |
| `服务启动报「不支持 --link-listen」` | 版本太老，需 0.4.0+ |

---

## 8. 附：一页速查

```bash
# hub
openssl rand -hex 16                                    # → cluster_token
echo 'cluster_token = "<token>"' > ~/.lyzbot/nodes.toml && chmod 600 ~/.lyzbot/nodes.toml
lyzbot serve --bind 127.0.0.1:8787 --link-listen 0.0.0.0:8788
#   ↑ 记下打印的 SHA-256 指纹；防火墙开 8788/tcp

# 每个客户端
lyzbot serve --link-to <hub-ip>:8788 --link-name <name> \
             --link-token <token> --link-pin <指纹>

# 验证（hub 上）
TOK=$(cat ~/.lyzbot/dashboard_token)
curl -s -H "Authorization: Bearer $TOK" http://127.0.0.1:8787/api/nodes   # 记下各节点 id
curl -s -H "Authorization: Bearer $TOK" "http://127.0.0.1:8787/api/status?node=<id>"
```

---

## 9. 通过 nginx 对外提供服务（HTTPS 反代 + 链路长连接）

> 适用：lyzbot **0.4.0+**。**不需要改代码**——dashboard/serve 绑定回环，nginx 在前台做 TLS 终止（HTTP/SSE）与 TCP 透传（链路）。
> 两条对外通道的接入方式不同：**HTTP/SSE 由 nginx 终止 TLS 后反代**；**组网链路必须原样透传**（协议自带 TLS1.3 + 证书指纹固定，nginx 不能终止它的 TLS）。

拓扑：

```
                                  nginx（公网 443 / 8443）
 内网节点 ──TLS长连接(指纹固定)──▶ 8443/tcp ──TCP透传──▶ 127.0.0.1:8788  (lyzbot --link-listen)
 浏览器/脚本 ──HTTPS──▶          443 ──反代──▶ 127.0.0.1:8787 (lyzbot dashboard/serve --bind)
```

服务节点启动（都绑回环，无需 `--insecure-plain-http`）：

```bash
lyzbot serve --bind 127.0.0.1:8787 --link-listen 127.0.0.1:8788
# 需要 Web UI 用 dashboard：lyzbot dashboard --bind 127.0.0.1:8787 --link-listen 127.0.0.1:8788
# 前提：~/.lyzbot/nodes.toml 顶层有 cluster_token（--link-listen 必须有）
```

### 9.1 nginx 反代（HTTP API + SSE 长连接）

`/etc/nginx/conf.d/lyzbot.conf`：

```nginx
server {
    listen 443 ssl;                      # ssl http2 可选
    server_name dash.example.com;

    ssl_certificate     /etc/nginx/certs/fullchain.pem;
    ssl_certificate_key /etc/nginx/certs/privkey.pem;

    # 可选：再加一层 basic auth / IP 白名单
    # auth_basic "lyzbot";
    # auth_basic_user_file /etc/nginx/.htpasswd;

    location / {
        proxy_pass http://127.0.0.1:8787;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header Connection "";      # 不用 upgrade：lyzbot 没有 WebSocket，只有 SSE

        # ↓↓ SSE (/api/events) 长连接必须的几个设置 ↓↓
        proxy_buffering off;                 # 不关 SSE 事件会被 nginx 攒着不下发
        proxy_cache off;
        gzip off;
        proxy_read_timeout 3600s;            # 默认 60s；lyzbot 每 15s 有 : ping，拉长更保险
        proxy_send_timeout 3600s;
    }
}
```

要点：

- **只有 `/api/events` 是长连接**（SSE），其余都是短请求；lyzbot 每个连接独立 spawn，SSE 不会阻塞其他 API。
- 鉴权照旧：浏览器打开一次 `https://dash.example.com/?t=<dashboard_token>` 换 `lyzbot_dash` cookie（HttpOnly / SameSite=Strict）；脚本用 `Authorization: Bearer <token>`。`?t=` 会进 nginx access log——脚本访问优先用 Bearer，或对该 location 关 `access_log`。
- 写操作（手动 `--allow-write` 才开）POST 需带 `X-Requested-With: lyzbot-dashboard`（CSRF 保护），nginx 默认透传自定义头，无需配置。
- lyzbot 发的 cookie 不带 `Secure`（按明文 HTTP 设计）；想补上可加 `proxy_cookie_flags lyzbot_dash secure httponly samesite=strict;`（nginx ≥ 1.19.3）。
- 安全默认值照旧：**别开 `--allow-write` / `--all` / `--cluster-share-content`**，这些都是数据暴露面。

### 9.2 链路长连接透传（nginx stream 模块）

链路是「rustls TLS1.3 + 自签证书 + SHA-256 指纹固定」，TLS 是**端到端**的，nginx 只能做纯 TCP 转发——**不要**配 `ssl_certificate` / `proxy_ssl`（会让指纹校验失败）。用 `stream {}` 块（在 `nginx.conf` 主上下文，不在 `http{}` 里）：

```nginx
stream {
    server {
        listen 8443;                    # 对外端口
        proxy_pass 127.0.0.1:8788;
        proxy_connect_timeout 5s;
        proxy_timeout 5m;               # 链路 20s 一次 ping，不会空闲触发
        proxy_socket_keepalive on;
    }
}
```

- 前提：nginx 带 stream 模块（`nginx -V 2>&1 | grep -- --with-stream`；Debian/Ubuntu 可 `apt install libnginx-mod-stream`）。
- **不要开 `proxy_protocol`**（lyzbot 不解析 PROXY protocol）。
- 客户端不变：`lyzbot serve --link-to dash.example.com:8443 --link-name home --link-token <cluster_token> --link-pin <hub打印的指纹>`。指纹仍取 hub 启动时打印的 `证书指纹 SHA-256`（透传不影响）。
- 防火墙只放 443 / 8443；8787 / 8788 只监听 127.0.0.1。
- 说明：hub 日志里的 `peer` 会显示 nginx 的 `127.0.0.1:端口`（正常现象，不影响功能；节点身份由 hello 帧的 host/id 决定）。

### 9.3 只允许 80/443 时：单 443 同时跑 HTTPS + 链路（SNI 分流，推荐）

问题：nginx 的 `http` server 已占用 443，链路的 TLS 又必须端到端透传，一个端口不能同时给两个 TCP 监听器。
解法：**nginx `stream` 块接管 443**，用 `ssl_preread` 读 ClientHello 里的 SNI 分流——
SNI 是 `lyzbot-link` 的走链路透传，其余全部转给 nginx 自己的 HTTPS server（挪到回环内部端口）。
对外只有 **443**（80 照旧做 http→https 跳转），不需要任何额外端口。

原理：lyzbot 链路客户端固定发 SNI=`lyzbot-link`（`src/link.rs` 写死），
其余浏览器访问带的是你的域名（如 `dash.example.com`），互不冲突。
`ssl_preread` 只看明文 ClientHello，不终止 TLS，链路证书指纹校验端到端不受影响。

`/etc/nginx/nginx.conf`（在**主上下文**里加 stream 块，与 http 块并列）：

```nginx
stream {
    map $ssl_preread_server_name $lyzbot_backend {
        lyzbot-link   127.0.0.1:8788;   # lyzbot 组网链路：TLS 原样透传
        default       127.0.0.1:9443;   # 其余（所有浏览器 HTTPS）交给 nginx http 层
    }
    server {
        listen 443;
        ssl_preread on;
        proxy_pass $lyzbot_backend;
        proxy_connect_timeout 5s;       # 链路侧要求
        proxy_timeout 5m;               # 链路 20s 一次 ping，不会空闲触发
        proxy_socket_keepalive on;
    }
}
```

http 层：把现有的 `listen 443 ssl` server 改到回环内部端口，其它配置（证书/反代/SSE）不变：

```nginx
# 80 留给跳转（可选）
server {
    listen 80;
    server_name dash.example.com;
    return 301 https://$host$request_uri;
}

server {
    listen 127.0.0.1:9443 ssl;          # ← 由 stream 的 default 转发进来
    http2 on;                           # nginx >= 1.25.1；老版本写 listen ... ssl http2;
    server_name dash.example.com;

    ssl_certificate     /etc/nginx/certs/fullchain.pem;
    ssl_certificate_key /etc/nginx/certs/privkey.pem;

    location / {
        proxy_pass http://127.0.0.1:8787;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header Connection "";
        proxy_buffering off;            # SSE
        proxy_cache off;
        gzip off;
        proxy_read_timeout 3600s;
        proxy_send_timeout 3600s;
    }
}
```

要点 / 注意事项：

- **该 nginx 上所有 `listen 443` 的 vhost 都要挪到 `127.0.0.1:9443`**（stream 独占 443）。SNI 分流对浏览器无感，域名/证书不用动。
- nginx 需带 `ngx_stream` 与 `ngx_stream_ssl_preread_module`（`nginx -V 2>&1 | grep -- --with-stream`；Debian/Ubuntu 若为动态模块需 `load_module modules/ngx_stream_module.so;`）。
- 客户端节点连接地址写 443：`lyzbot serve --link-to dash.example.com:443 --link-name home --link-token <cluster_token> --link-pin <hub指纹>`（`--link-pin` 仍是 hub 启动时打印的 SHA-256 指纹）。
- 想让 nginx access log 记到真实客户端 IP（stream 转发后 http 层看到的是 127.0.0.1）：在 stream server 加 `proxy_protocol on;`，http server 改 `listen 127.0.0.1:9443 ssl proxy_protocol;` 并加 `set_real_ip_from 127.0.0.1; real_ip_header proxy_protocol;`（lyzbot 自身不用 client IP，纯日志用，可选）。
- 别在 stream 里加 `proxy_ssl on` / `ssl_certificate`（那是终止 TLS，会破坏链路指纹校验）。

**另一条路（更土但更简单）：链路放 80。** 链路是「TLS over 任意 TCP 端口」，不要求 443：
`stream { server { listen 80; proxy_pass 127.0.0.1:8788; } }`（或 hub 直接 `--link-listen 0.0.0.0:80`），
节点 `--link-to hub:80`；443 完全留给 HTTPS 不变。缺点：占掉 80 的 http 跳转/ACME 验证，
且个别网络对"80 端口上跑 TLS"有审计/中间盒干扰。**首选还是 9.3 的 443 SNI 分流。**

### 9.3.1 验证 443 分流

```bash
# ① 链路 SNI → 应看到 lyzbot 自签证书（subject/issuer 含 lyzbot link，和 hub 打印的指纹一致）
openssl s_client -connect dash.example.com:443 -servername lyzbot-link </dev/null 2>/dev/null \
  | openssl x509 -noout -fingerprint -sha256 -subject
# ② 正常 HTTPS（域名 SNI）→ 应看到你的正式证书
openssl s_client -connect dash.example.com:443 -servername dash.example.com </dev/null 2>/dev/null \
  | openssl x509 -noout -subject
# ③ HTTPS API
curl -sS -H "Authorization: Bearer $(cat ~/.lyzbot/dashboard_token)" https://dash.example.com/api/status
# ④ 链路：节点日志连上（或 hub journal 有 'link ... 上线' 记录），hub /api/nodes 里 link:true
```

### 9.4 验证

```bash
# HTTPS API（Bearer）
curl -sS -H "Authorization: Bearer $(cat ~/.lyzbot/dashboard_token)" https://dash.example.com/api/status
# SSE 长连接：应持续输出 data: 帧 + 空闲 : ping
curl -N -H "Authorization: Bearer $TOKEN" https://dash.example.com/api/events
# 链路：hub 日志有连接记录（带 peer/host），hub /api/nodes 里该节点 link:true
journalctl --user -u lyzbot-hub -n 20 -o cat
curl -sS -H "Authorization: Bearer $TOKEN" http://127.0.0.1:8787/api/nodes
```

### 9.5 排查

| 现象 | 原因/处理 |
|---|---|
| SSE 打开后一直空白/不更新 | nginx 没关 `proxy_buffering`（或开了 gzip）→ 照 9.1 配置 |
| SSE 一两分钟就断 | `proxy_read_timeout` 太短或被上层 LB 掐；调到 3600s 并检查中间云 LB 的空闲超时 |
| 链路握手失败/日志 `TLS 握手失败（证书指纹不匹配？）` | nginx 在 stream 里配了 `proxy_ssl`/`ssl_certificate` 终止了 TLS → 删掉，保持纯 TCP 透传 |
| 链路节点连不上（超时） | stream 模块没加载 / 8443 防火墙没开 / 地址写错 |
| `?t=` 在日志里泄露 token | 改用 `Authorization: Bearer`，或对该 location 设 `access_log off;` |
| dashboard 起不来：`拒绝绑定非回环地址` | 绑 `127.0.0.1:8787`（nginx 同机反代时不需要对外绑） |
