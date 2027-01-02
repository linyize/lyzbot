---
name: lyzbot-linux-ops
description: Linux 上跑/升级 lyzbot 的要点：systemd --user 常驻、journald 与 supervise 日志、升级验收链、多 profile 与 dashboard --all
---

# Linux 节点运维（lyzbot）

## 常驻与重启

- 用户级 systemd：`systemctl --user status|restart lyzbot.service lyzbot-wecom.service ...`；unit 里的 `ExecStart` 等价于 `[supervise] roles`。
- 没有 systemd 时用 `lyzbot supervise run`（日志落 `<data_dir>/logs/<角色>.log`）。
- 长任务用 `systemd-run --user --unit=<名> --collect ...` 独立 cgroup 跑；不要在会随网关重启被杀的前台会话里跑长任务。

## 日志

- 走 systemd 的角色日志在 `journalctl --user -u lyzbot-wecom -n 50 --no-pager`；supervise 跑时另落文件 `<data_dir>/logs/<角色>.log`。
- 企微断连排查固定看三行：`disconnected_event` → `ws 断开 ... Connection reset` → `订阅成功`（据此算出丢消息的时间窗）。

## 升级验收（只看版本号不够）

1. `lyzbot --version`（换二进制用 rename/inode 覆盖，正在跑的不受影响）；
2. `systemctl --user is-active` 各 unit 或 `lyzbot supervise status`；
3. `curl -H "Authorization: Bearer <token>" /api/status`：新参数生效（如 `"all": true`）＋ `/api/nodes`；
4. `logs/<角色>.log` 或 journal 有新行在长；
5. 改了 `web/*` 必须重编（`include_str!` 内嵌）并重启 dashboard 才生效。

## 多 profile

- `lyzbot profile ...`；dashboard 的配置档选择器/管理表要 **0.7.0+ + `dashboard --all`**（只读远程节点时管理表隐藏，远端也要 `--all`）。
- 一个通道凭据只能被一个进程持有：测 `--profile X supervise start` 前确认 0.7.2+（0.7.2 起 `spawn_role` 会传 `LYZBOT_PROFILE`/`LYZBOT_HOME`；旧版会回落默认 profile 拿真实凭据抢同一长连接）。
- 隔离测试要用隔离数据目录（`LYZBOT_HOME=/tmp/xxx`），不是只加 `--profile`。

## 常见坑

- 终端工具里 `sleep` 轮询等长任务不可靠：长命令放后台、用短命令轮询（execute_code 约 300s 硬超时）。
- 代理/墙：`Proxy` 环境让国内 API 也走代理时连接会僵死；下载国外资源用单线程 + 本机代理。
- 守则：未经要求不写/改/删；改别人仓库不代 push。
