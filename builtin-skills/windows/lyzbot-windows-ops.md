---
name: lyzbot-windows-ops
description: Windows 上跑/升级 lyzbot 的要点：无 systemd 的常驻入口、重启通道别杀自己回合、升级脚本别碰 config.toml、ps1 编码坑
---

# Windows 节点运维（lyzbot）

## 常驻与自启（没有 systemd）

- 常驻进程是 `lyzbot supervise run`（多角色监督器）；`[supervise] roles` 就是 Linux 侧 systemd unit 的 ExecStart 等价物，改了它 = 改了各角色启动命令，生效靠重启 supervise 进程本身（`lyzbot supervise restart`）。
- 无管理员权限时：`schtasks /create /ru Administrator` 和 `/sc onlogon` 都会 Access denied；开机自启唯一入口是一个 vbs → `launch-supervise.ps1` → `supervise run`（放启动文件夹）。
- 旧的单角色 vbs/启动脚本（如分别拉起 qq / wecom 的）必须删掉，否则同一凭据会被起两套进程。

## 重启通道进程：别在自己的回合里杀自己

- 代理（agent）正在处理消息时去杀/重启**自己所在通道**的进程 → 这一轮回复被切断、用户丢消息（现象：消息无响应、日志无报错）。
- 要重启通道进程：交给用户/外部脚本，或先回复完再延迟执行；优先用机制化的 `supervise.ctrl`（`lyzbot supervise restart`）而不是手写任务计划杀进程。
- 升级换 exe 后旧进程仍在跑旧代码：换完必须重启 supervise（0.7.1+ 的 `/升级`·`/restart` 会自动做）。

## 升级验收（只看版本号不够）

1. `lyzbot --version` 是新版本号；
2. `lyzbot supervise status`：各角色都在跑；
3. `curl /api/status`：新参数确实生效（如多 profile 的 `"all": true`）；`/api/nodes` 看 link 是否 true；
4. `logs/<角色>.log` 还在增长（0.7.0 曾出现日志挤到 `logs/--profile.log` 的回归）；
5. 升级后检查 `config.toml` 里 `[supervise]` 段还在。

## 自写升级脚本的两条红线

- **只回滚 exe，别备份/覆盖 config.toml**：曾出现脚本在换 exe 后 3 秒自检窗口误判 supervise 未运行 → 走回滚把 config.toml 覆盖回旧快照，`[supervise]` roles 整段丢失。自检要轮询等进程稳定，别用固定 3 秒窗口。
- 凭据是明文（cluster_token、企微 secret、模型 key 都在 config.toml 及其备份里）：备份别放会被同步/分享的位置。

## PowerShell 工具坑

- 复杂命令内联在终端里跑常无输出、中文乱码 → 写成 `.ps1` 文件再执行。
- `Out-File -Encoding utf8` 会写 BOM → 中间文件改用 `[IO.File]::WriteAllText($p, $s, [Text.UTF8Encoding]::new($false))`。

## 多 profile

- `lyzbot profile ...` 管 profile；dashboard 的多 profile 选择器/管理表需要 **0.7.0+ 二进制 + 启动参数 `--all`**。
- 0.7.2+ `supervise` 会把 `LYZBOT_PROFILE`/`LYZBOT_HOME` 传给子进程；此前 `--profile X supervise start` 的子进程会回落默认 profile（拿默认凭据起通道、抢线上长连接）。
