/* lyzbot 控制台（vanilla JS，无外部依赖；只读 + 可写操作 + 多配置档/子代理/组网只读） */
(function () {
  "use strict";

  const $ = (id) => document.getElementById(id);
  const esc = (s) =>
    String(s == null ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");

  // 中文映射（角色 / 服务状态）
  const ROLE_ZH = { user: "用户", assistant: "助手", system: "系统", tool: "工具" };
  const roleZh = (r) => ROLE_ZH[r] || r;
  const STATE_ZH = {
    active: "运行中",
    running: "运行中",
    inactive: "已停止",
    failed: "启动失败",
    activating: "启动中",
    deactivating: "停止中",
    reloading: "重载中",
  };
  // 服务状态：已知状态给中文；未知时返回原文（附在卡片里做兜底）
  function stateKnown(st) {
    return !!STATE_ZH[String(st || "").split("/")[0]];
  }
  // 通道名友好中文显示（值保留原始名）
  const CHAN_ZH = { qq: "QQ", wecom: "企业微信", weixin: "微信" };
  const chanZh = (c) => CHAN_ZH[c] || c;

  // 运行时状态：当前配置档（--all 时可切）、当前节点（联机只读）、是否允许写
  let CUR_PROFILE = "";
  let CUR_NODE = "";
  let WRITE = false;
  let ALL = false;

  function withProfile(path) {
    let out = path;
    const add = (k, v) => {
      out += (out.includes("?") ? "&" : "?") + k + "=" + encodeURIComponent(v);
    };
    if (CUR_PROFILE) add("profile", CUR_PROFILE);
    if (CUR_NODE) add("node", CUR_NODE);
    return out;
  }

  async function api(path) {
    const r = await fetch(withProfile(path), { credentials: "same-origin" });
    if (r.status === 401) throw new Error("未授权：请用 /?t=<token> 打开");
    const text = await r.text();
    let data;
    try {
      data = JSON.parse(text);
    } catch (e) {
      return text;
    }
    if (!r.ok) throw new Error((data && data.error) || r.status);
    return data;
  }

  // POST 写操作：带 X-Requested-With（服务端 CSRF 校验）；
  // 若服务端开了写操作虚拟 MFA（403 提示 X-TOTP）→ 弹框输入 6 位验证码后带 X-TOTP 头重试一次
  async function post(path, body) {
    const send = (extra) =>
      fetch(withProfile(path), {
        method: "POST",
        credentials: "same-origin",
        headers: Object.assign(
          { "Content-Type": "application/json", "X-Requested-With": "lyzbot-dashboard" },
          extra || {}
        ),
        body: JSON.stringify(body || {}),
      });
    let r = await send();
    let text = await r.text();
    let data;
    try {
      data = JSON.parse(text);
    } catch (e) {
      data = { error: text };
    }
    if (r.status === 403 && data && typeof data.error === "string" && data.error.includes("X-TOTP")) {
      const code = prompt("写操作需要虚拟 MFA 验证码（6 位）");
      if (code && code.trim()) {
        r = await send({ "X-TOTP": code.trim() });
        text = await r.text();
        try {
          data = JSON.parse(text);
        } catch (e) {
          data = { error: text };
        }
      }
    }
    if (!r.ok) throw new Error((data && data.error) || r.status);
    return data;
  }

  // 同 post，但路径原样（不拼当前 CUR_PROFILE）——配置档管理动作显式带 ?profile= 自己指定目标
  async function postDirect(path, body) {
    let mfa = "";
    const send = () =>
      fetch(path, {
        method: "POST",
        credentials: "same-origin",
        headers: Object.assign(
          { "Content-Type": "application/json", "X-Requested-With": "lyzbot-dashboard" },
          mfa ? { "X-TOTP": mfa } : {}
        ),
        body: JSON.stringify(body || {}),
      });
    let r = await send();
    let text = await r.text();
    let data;
    try {
      data = JSON.parse(text);
    } catch (e) {
      data = { error: text };
    }
    if (r.status === 403 && data && typeof data.error === "string" && data.error.includes("X-TOTP")) {
      const code = prompt("写操作需要虚拟 MFA 验证码（6 位）");
      if (code && code.trim()) {
        mfa = code.trim();
        r = await send();
        text = await r.text();
        try {
          data = JSON.parse(text);
        } catch (e) {
          data = { error: text };
        }
      }
    }
    if (!r.ok) throw new Error((data && data.error) || r.status);
    return data;
  }

  function fmtTime(ts) {
    if (!ts) return "—";
    const d = new Date(ts * 1000);
    const p = (n) => String(n).padStart(2, "0");
    return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}`;
  }
  function fmtNum(n) {
    n = Number(n || 0);
    if (n >= 1e6) return (n / 1e6).toFixed(2) + "M";
    if (n >= 1e3) return (n / 1e3).toFixed(1) + "k";
    return String(n);
  }

  let toastTimer = null;
  function toast(msg) {
    const el = $("toast");
    el.textContent = msg;
    el.classList.remove("hidden");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.add("hidden"), 3500);
  }

  // loadStatus 并发去重：其它标签（定时任务按钮/记忆编辑）依赖 WRITE 标志，先等一次 status 回来
  let statusInFlight = null;
  function ensureStatus() {
    if (!statusInFlight) {
      statusInFlight = loadStatus().finally(() => {
        statusInFlight = null;
      });
    }
    return statusInFlight;
  }

  // ---------------- 概览 ----------------
  async function loadStatus() {
    const d = await api("/api/status");
    $("pill-model").textContent = "模型：" + (d.model || "?");
    const chList = (d.channels || []).map(chanZh);
    const ch = chList.join(" / ");
    const p = $("pill-chan");
    p.textContent = "通道：" + (ch || "无");
    p.className = "pill " + (ch ? "ok" : "warn");
    const pp = $("pill-pause");
    pp.textContent = d.paused ? "已暂停" : "运行中";
    pp.className = "pill " + (d.paused ? "warn" : "ok");

    // 写模式：暂停/恢复按钮（远端节点只读，不给写按钮）
    WRITE = !!d.write && !CUR_NODE;
    const wa = $("write-actions");
    if (WRITE) {
      wa.classList.remove("hidden");
      const bp = $("btn-pause");
      bp.textContent = d.paused ? "▶️ 恢复" : "⏸ 暂停";
      bp.dataset.paused = d.paused ? "1" : "0";
    } else {
      wa.classList.add("hidden");
    }
    // 联机节点选择器（nodes.toml 有远端节点才显示）
    initNodes().catch(() => {});
    // 多配置档选择器
    ALL = !!d.all;
    if (ALL && !CUR_NODE) loadLocalProfiles().catch(() => {});
    if (!CUR_PROFILE && d.profile && d.profile !== "default") CUR_PROFILE = d.profile;

    const cards = [
      ["会话", d.sessions],
      ["消息", d.messages],
      ["定时任务", `${d.cron_enabled ?? "?"}/${d.cron ?? "?"} 启用`],
      ["工具", d.tools],
      ["技能", d.skills],
      ["数据库", (d.db_size_mb != null ? d.db_size_mb.toFixed(2) : "?") + " MB"],
      [
        "配置档",
        (d.display_name
          ? `${d.display_name} (${d.profile || "default"})`
          : d.profile === "default" || !d.profile
          ? "默认（基目录）"
          : d.profile),
      ],
      ...(d.description ? [["配置档说明", d.description]] : []),
      ["模型接口", (d.api_base || "").replace(/^https?:\/\//, "")],
    ];
    let html = cards
      .map(
        ([k, v]) =>
          `<div class="card${k === "模型接口" ? " wide" : ""}"><div class="k">${esc(k)}</div><div class="v${
            k === "模型接口" ? " small" : ""
          }">${esc(v)}</div></div>`
      )
      .join("");
    const svc = (d.services || [])
      .map(
        (s) =>
          `<div class="card ${s.running ? "ok" : "bad"}"><div class="k">服务 · ${esc(s.unit)}</div><div class="v small">${
            s.running ? "✅ 运行中" : "⚠️ 未运行"
          }${
            stateKnown(s.state) ? "" : ` <span class="dim">${esc(s.state || "")}</span>`
          }</div></div>`
      )
      .join("");
    if (d.db_error) html += `<div class="card bad"><div class="k">数据库</div><div class="v small">${esc(d.db_error)}</div></div>`;
    if (d.config_error) html += `<div class="card bad"><div class="k">配置</div><div class="v small">${esc(d.config_error)}</div></div>`;
    $("overview").innerHTML = html + svc;
    loadEnv().catch(() => {});
  }

  // ---------------- 环境信息（硬件配置/OS/硬件状态；远程节点经 ?node= 代理） ----------------
  function fmtUptime(s) {
    if (s == null) return "不可用";
    s = Number(s);
    const d = Math.floor(s / 86400), h = Math.floor((s % 86400) / 3600), m = Math.floor((s % 3600) / 60);
    if (d > 0) return `${d} 天 ${h} 小时`;
    if (h > 0) return `${h} 小时 ${m} 分`;
    return `${m} 分钟`;
  }
  function fmtGB(mb) {
    if (mb == null) return "不可用";
    if (Number(mb) < 1024) return `${Math.round(Number(mb))} MB`;
    return (Number(mb) / 1024).toFixed(1) + " GB";
  }
  async function loadEnv() {
    const el = $("env");
    if (!el) return;
    let d;
    try {
      d = await api("/api/env");
    } catch (e) {
      el.innerHTML = `<div class="card bad"><div class="k">环境</div><div class="v small">${esc((e && e.message) || e)}</div></div>`;
      return;
    }
    const h = d.host || {};
    const cpu = d.cpu || {};
    const mem = d.mem || {};
    const cards = [];
    const add = (k, v, wide, small) =>
      cards.push(`<div class="card${wide ? " wide" : ""}"><div class="k">${esc(k)}</div><div class="v${small ? " small" : ""}">${v}</div></div>`);
    add("主机", esc(h.hostname || "—"));
    add("操作系统", esc(h.os || "—") + (h.kernel ? ` <span class="dim">· 内核 ${esc(h.kernel)}</span>` : ""), true, true);
    add("运行时长", esc(fmtUptime(h.uptime_secs)));
    if (d.platform) add("平台", esc(d.platform) + " / " + esc(d.arch || ""));
    if (cpu.model)
      add("CPU", `${esc(cpu.model)}${cpu.cores ? ` <span class="dim">· ${cpu.cores} 核</span>` : ""}`, true, true);
    else if (cpu.cores) add("CPU 核数", String(cpu.cores));
    const loads = Array.isArray(cpu.load) && cpu.load.length ? cpu.load.map((x) => Number(x).toFixed(2)).join(" / ") : "";
    if (loads || cpu.usage_pct != null) {
      const parts = [];
      if (loads) parts.push("负载 " + loads);
      if (cpu.usage_pct != null) parts.push("占用 " + Number(cpu.usage_pct).toFixed(1) + "%");
      add("CPU 负载", esc(parts.join(" · ")));
    }
    if (mem.total_mb != null) {
      const pct = mem.total_mb > 0 ? ((mem.total_mb - (mem.avail_mb || 0)) * 100) / mem.total_mb : 0;
      add(
        "内存",
        `${fmtGB(mem.avail_mb)} 可用 / ${fmtGB(mem.total_mb)}${mem.total_mb ? ` <span class="dim">· 已用 ${pct.toFixed(0)}%</span>` : ""}`,
        false,
        true
      );
    }
    const disks = Array.isArray(d.disks) ? d.disks : [];
    if (disks.length) {
      const lines = disks
        .map(
          (x) =>
            `<div>${esc(x.mount)} <span class="dim">${fmtGB(x.used_mb)} / ${fmtGB(x.total_mb)}</span> ${esc(
              String(x.used_pct)
            )}%</div>`
        )
        .join("");
      add(`磁盘（${disks.length}）`, lines, true, true);
    } else {
      add("磁盘", "不可用");
    }
    const temps = Array.isArray(d.temps) ? d.temps : [];
    if (temps.length) {
      const mx = temps.reduce((a, b) => (Number(b.temp_c) > Number(a.temp_c) ? b : a));
      add(
        "温度",
        `${esc(Number(mx.temp_c).toFixed(1))}°C <span class="dim">· ${esc(mx.name)}（${temps.length} 个传感器）</span>`,
        false,
        true
      );
    }
    // 网络：只展示内网 IP + 外网 IP（其余网络明细已裁）
    const nw = d.network || {};
    add(
      "内网 IP",
      nw.local_ip ? `<span class="mono">${esc(nw.local_ip)}</span>` : `<span class="dim">不可用</span>`,
      true,
      true
    );
    add(
      "外网 IP",
      nw.public_ip
        ? `<span class="mono">${esc(nw.public_ip)}</span>${
            nw.public_ip_source ? ` <span class="dim">· ${esc(nw.public_ip_source)}</span>` : ""
          }`
        : `<span class="dim">不可用（探测失败）</span>`,
      true,
      true
    );
    if (d.lyzbot_version)
      add(
        "lyzbot 版本",
        esc(d.lyzbot_version) + (d.cached_age_secs != null ? ` <span class="dim">· 缓存 ${esc(String(d.cached_age_secs))}s</span>` : ""),
        true,
        true
      );
    el.innerHTML = cards.join("");
  }

  async function loadSkillsTools() {
    const [sk, tl] = await Promise.all([api("/api/skills"), api("/api/tools")]);
    const skHtml = (sk.skills || [])
      .map(
        (s) =>
          `<tr><td class="mono">${esc(s.category ? s.category + "/" : "")}${esc(s.name)}</td><td class="dim">${esc(
            s.description
          )}</td></tr>`
      )
      .join("");
    const tlHtml = (tl.tools || [])
      .map((t) => `<tr><td class="mono">${esc(t.name)}</td><td class="dim">${esc(t.description)}</td></tr>`)
      .join("");
    $("skills-tools").innerHTML =
      `<h2>技能（${(sk.skills || []).length}）</h2><table><tr><th>名称</th><th>描述</th></tr>${
        skHtml || '<tr><td colspan="2" class="empty">（暂无技能）</td></tr>'
      }</table>` +
      `<h2>工具（${(tl.tools || []).length}）</h2><table><tr><th>名称</th><th>描述</th></tr>${
        tlHtml || '<tr><td colspan="2" class="empty">（暂无工具）</td></tr>'
      }</table>`;
  }

  // ---------------- 会话 ----------------
  let curSession = null;

  async function loadSessions() {
    await ensureStatus().catch(() => {});
    const d = await api("/api/sessions");
    const rows = (d.sessions || [])
      .map(
        (s) =>
          `<tr class="clickable" data-session="${esc(s.session)}"><td class="mono">${esc(s.session)}</td><td>${esc(
            s.messages
          )}</td><td>${fmtTime(s.last_ts)}</td><td class="dim">${esc(s.preview)}</td>` +
          (WRITE
            ? `<td><button class="mini sess-del" data-session="${esc(s.session)}">删除</button></td>`
            : "") +
          `</tr>`
      )
      .join("");
    $("sess-list").innerHTML = `<table><tr><th>会话</th><th>条数</th><th>最后活动</th><th>最后消息</th>${
      WRITE ? "<th>操作</th>" : ""
    }</tr>${rows || `<tr><td colspan="${WRITE ? 5 : 4}" class="empty">（暂无会话）</td></tr>`}</table>`;
    document.querySelectorAll("#sess-list tr.clickable").forEach((tr) => {
      tr.addEventListener("click", (ev) => {
        if (ev.target && ev.target.closest && ev.target.closest(".sess-del")) return;
        openSession(tr.dataset.session);
      });
    });
    document.querySelectorAll("#sess-list .sess-del").forEach((b) =>
      b.addEventListener("click", (ev) => {
        ev.stopPropagation();
        deleteSession(b.dataset.session);
      })
    );
  }

  async function deleteSession(key) {
    if (!confirm(`删除会话「${key}」的全部消息？（不可恢复）`)) return;
    try {
      const r = await post("/api/sessions/delete", { session: key });
      toast(`已删除会话「${key}」（${r.deleted ?? 0} 行）`);
      curSession = null;
      $("sess-view").classList.add("hidden");
      $("sess-list").classList.remove("hidden");
      loadSessions().catch(() => {});
      loadStatus().catch(() => {});
    } catch (e) {
      toast(String(e));
    }
  }

  async function openSession(key) {
    curSession = key;
    const d = await api(`/api/sessions/${encodeURIComponent(key)}/messages?limit=200`);
    const msgs = (d.messages || [])
      .map(
        (m) =>
          `<div class="msg role-${esc(m.role)}"><div class="meta">${esc(roleZh(m.role))} · ${fmtTime(m.ts)} · #${esc(
            m.id
          )}</div><div class="content">${m.role === "assistant" ? mdToHtml(m.content) : esc(m.content)}</div></div>`
      )
      .join("");
    const sum = d.summary ? `<h2>会话摘要</h2><div class="mem-item">${esc(d.summary)}</div>` : "";
    $("sess-view").innerHTML =
      `<div class="head"><span class="key">${esc(key)}</span><span class="dim">${(d.messages || []).length} 条（最近 200）</span>` +
      (WRITE ? `<button id="sess-del-one">🗑 删除会话</button>` : "") +
      `<button id="sess-back">← 返回列表</button></div>${sum}${msgs || '<div class="empty">（暂无消息）</div>'}`;
    $("sess-list").classList.add("hidden");
    $("sess-view").classList.remove("hidden");
    if (WRITE && $("sess-del-one")) {
      $("sess-del-one").addEventListener("click", () => deleteSession(key));
    }
    $("sess-back").addEventListener("click", () => {
      curSession = null;
      $("sess-view").classList.add("hidden");
      $("sess-list").classList.remove("hidden");
      loadSessions().catch((e) => toast(String(e)));
    });
  }

  // ---------------- 用量 ----------------
  async function loadUsage() {
    const d = await api("/api/usage?days=30");
    const days = (d.days || []).slice().reverse(); // 最近的在上
    const max = Math.max(1, ...days.map((x) => x.prompt + x.completion));
    const bars = days
      .map((x) => {
        const tot = x.prompt + x.completion;
        const w = Math.max(1, Math.round((tot / max) * 100));
        return `<div class="bar-row"><span class="bar-label">${esc(x.day)}</span><span class="bar-track"><span class="bar-fill" data-w="${w}"></span></span><span class="bar-val">${fmtNum(
          x.prompt
        )} + ${fmtNum(x.completion)}</span></div>`;
      })
      .join("");
    $("usage-days").innerHTML = `<h2>近 30 天用量（输入 + 输出 tokens）</h2>${
      bars || '<div class="empty">（暂无用量记录）</div>'
    }`;
    // CSP 禁 inline style 属性，宽度用 CSSOM 赋（允许）
    $("usage-days")
      .querySelectorAll(".bar-fill")
      .forEach((el) => {
        el.style.width = el.dataset.w + "%";
      });
    const rows = (d.by_session || [])
      .map(
        (s) =>
          `<tr><td class="mono">${esc(s.session)}</td><td>${fmtNum(s.prompt)}</td><td>${fmtNum(s.completion)}</td><td>${fmtNum(
            s.prompt + s.completion
          )}</td></tr>`
      )
      .join("");
    $("usage-sess").innerHTML = `<h2>按会话用量（前 20）</h2><table><tr><th>会话</th><th>输入</th><th>输出</th><th>合计</th></tr>${
      rows || '<tr><td colspan="4" class="empty">（暂无记录）</td></tr>'
    }</table>`;
  }

  // ---------------- 定时任务 ----------------
  let cronEditId = null;
  let cronRows = [];

  async function loadCron() {
    await ensureStatus().catch(() => {});
    const d = await api("/api/cron?full=1");
    cronRows = d.cron || [];
    const rows = cronRows
      .map(
        (c) =>
          `<tr><td>${esc(c.id)}</td><td class="mono">${esc(c.cron)}</td><td>${c.enabled ? "✅ 启用" : "⛔ 停用"}</td><td class="mono">${esc(
            c.target
          )}</td><td>${fmtTime(c.last_run)}</td><td>${esc(c.script)}</td><td class="dim">${esc(c.prompt)}</td>` +
          (WRITE
            ? `<td class="ops"><button class="mini cron-run" data-id="${esc(c.id)}" title="立即执行一次（不等到点）">▶ 立即执行</button>` +
              `<button class="mini cron-edit" data-id="${esc(c.id)}">编辑</button>` +
              `<button class="mini cron-toggle" data-id="${esc(c.id)}" data-en="${c.enabled ? "1" : "0"}">${
                c.enabled ? "停用" : "启用"
              }</button>` +
              `<button class="mini cron-del" data-id="${esc(c.id)}">删除</button></td>`
            : "") +
          `</tr>`
      )
      .join("");
    $("cron-list").innerHTML = `<table><tr><th>编号</th><th>计划（cron）</th><th>状态</th><th>目标</th><th>上次触发</th><th>脚本</th><th>提示词</th>${
      WRITE ? "<th>操作</th>" : ""
    }</tr>${rows || `<tr><td colspan="${WRITE ? 8 : 7}" class="empty">（暂无定时任务）</td></tr>`}</table>`;
    renderCronForm();
    document.querySelectorAll(".cron-toggle").forEach((b) =>
      b.addEventListener("click", async () => {
        const en = b.dataset.en !== "1";
        try {
          await post(`/api/cron/${b.dataset.id}/toggle`, { enabled: en });
          toast(`定时任务 #${b.dataset.id} 已${en ? "启用" : "停用"}`);
          loadCron();
        } catch (e) {
          toast(String(e));
        }
      })
    );
    document.querySelectorAll(".cron-run").forEach((b) =>
      b.addEventListener("click", () => cronRunNow(b.dataset.id))
    );
    document.querySelectorAll(".cron-edit").forEach((b) =>
      b.addEventListener("click", () => {
        const c = cronRows.find((x) => String(x.id) === String(b.dataset.id));
        if (!c) return;
        cronEditId = c.id;
        renderCronForm(c);
        $("cf-cron").scrollIntoView({ block: "center" });
      })
    );
    document.querySelectorAll(".cron-del").forEach((b) =>
      b.addEventListener("click", async () => {
        if (!confirm(`删除定时任务 #${b.dataset.id}？（不可恢复）`)) return;
        try {
          await post(`/api/cron/${b.dataset.id}/delete`, {});
          toast(`已删除定时任务 #${b.dataset.id}`);
          if (String(cronEditId) === String(b.dataset.id)) cronEditId = null;
          loadCron();
        } catch (e) {
          toast(String(e));
        }
      })
    );
  }

  function renderCronForm(c) {
    const box = $("cron-form");
    if (!WRITE) {
      box.innerHTML = "";
      return;
    }
    const editing = cronEditId != null;
    box.innerHTML =
      `<h2>${editing ? `编辑定时任务 #${esc(cronEditId)}` : "新增定时任务"}</h2>` +
      `<div class="form-grid">` +
      `<label>计划（cron）<input id="cf-cron" placeholder="30 9 * * *" autocomplete="off"></label>` +
      `<label>目标<input id="cf-target" placeholder="local 或 qq:c2c:<openid>" autocomplete="off"></label>` +
      `<label>脚本（可选）<input id="cf-script" placeholder="scripts/ 下相对文件名" autocomplete="off"></label>` +
      `</div>` +
      `<textarea id="cf-prompt" class="edit-area" placeholder="触发时发给模型的提示词（prompt 与脚本至少给一个）"></textarea>` +
      `<div class="row">` +
      `<button id="cf-save">${editing ? "保存修改" : "添加"}</button>` +
      (editing ? `<button id="cf-cancel">取消编辑</button>` : "") +
      `</div>`;
    if (c) {
      $("cf-cron").value = c.cron || "";
      $("cf-target").value = c.target || "";
      $("cf-script").value = c.script || "";
      $("cf-prompt").value = c.prompt || "";
    }
    $("cf-save").addEventListener("click", async () => {
      const body = {
        cron: $("cf-cron").value.trim(),
        target: $("cf-target").value.trim(),
        script: $("cf-script").value.trim(),
        prompt: $("cf-prompt").value,
      };
      try {
        if (editing) {
          await post(`/api/cron/${cronEditId}/edit`, body);
          toast(`定时任务 #${cronEditId} 已保存`);
          cronEditId = null;
        } else {
          const r = await post("/api/cron/add", body);
          toast(`已添加定时任务 #${r.id}`);
        }
        loadCron();
      } catch (e) {
        toast(String(e));
      }
    });
    if (editing && $("cf-cancel")) {
      $("cf-cancel").addEventListener("click", () => {
        cronEditId = null;
        loadCron();
      });
    }
  }

  async function cronRunNow(id) {
    const out = $("cron-run-out");
    try {
      await post(`/api/cron/${id}/run`, {});
      out.classList.remove("hidden");
      out.textContent = `#${id} 执行中…（结果会显示在这里，期间可切换其它标签）`;
      toast(`定时任务 #${id} 已开始手动执行`);
      for (let i = 0; i < 300; i++) {
        await new Promise((r) => setTimeout(r, 2000));
        const r = await api(`/api/cron/run-result?id=${encodeURIComponent(id)}`);
        if (r.never) {
          out.textContent = `#${id} 无执行记录`;
          return;
        }
        if (r.running) continue;
        out.textContent = `#${id} 执行${r.ok ? "完成" : "失败"}（${fmtTime(r.finished)}）\n\n${r.output || "（无输出）"}`;
        toast(`定时任务 #${id} 执行${r.ok ? "完成" : "失败"}`);
        return;
      }
      out.textContent = `#${id} 仍在运行…稍后重试查看`;
    } catch (e) {
      toast(String(e));
      out.textContent = `#${id} 执行失败：${e}`;
      out.classList.remove("hidden");
    }
  }

  // ---------------- 设置（模型 / 审批白名单 / 扩展 / 运维） ----------------
  let provEdit = null;
  async function loadSettings() {
    await ensureStatus().catch(() => {});
    const root = $("set-body");
    if (CUR_NODE) {
      root.innerHTML = '<div class="empty">正在查看远程节点：设置面板仅本机可用（远端只读）。</div>';
      return;
    }
    const [m, ap, ex, st, tl] = await Promise.all([
      api("/api/model"),
      api("/api/approvals"),
      api("/api/extensions"),
      api("/api/status"),
      api("/api/tools"),
    ]);
    const wbtn = (cls, attrs, label) =>
      WRITE ? `<button class="mini ${cls}" ${attrs}>${label}</button>` : "";
    // --- 模型 ---
    const provRows = (m.providers || [])
      .map(
        (p) =>
          `<tr><td class="mono">${esc(p.name)}</td><td class="mono">${esc(p.model)}</td><td class="mono dim">${esc(
            p.api_base
          )}</td><td class="dim">${esc(p.reasoning_effort || "—")}${p.web_tools ? " · 联网" : ""}${
            p.has_key ? "" : " · 无key"
          }</td><td class="ops">${wbtn("mdl-set", `data-arg="${esc(p.name)}"`, "切换")}${wbtn(
            "pf-edit",
            `data-name="${esc(p.name)}"`,
            "编辑"
          )}${wbtn("pf-rm", `data-name="${esc(p.name)}"`, "删除")}</td></tr>`
      )
      .join("");
    const ov = m.override
      ? m.override.kind === "provider"
        ? `provider 覆盖：${esc(m.override.model)} @ ${esc(m.override.api_base)}`
        : `模型名覆盖：${esc(m.override.model)}`
      : "无覆盖（使用 config.toml 默认）";
    const effortOpts = [
      ["default", "服务器默认（不指定）"],
      ["none", "none（不思考）"],
      ["low", "low"],
      ["high", "high"],
      ["max", "max"],
    ]
      .map(
        ([v, label]) =>
          `<option value="${v}"${(m.reasoning_effort || "default") === v ? " selected" : ""}>${esc(label)}</option>`
      )
      .join("");
    const editingP = provEdit ? (m.providers || []).find((x) => x.name === provEdit) : null;
    const pf = editingP || {};
    const pfEffOpts = ["", "none", "low", "high", "max"]
      .map(
        (v) =>
          `<option value="${v}"${(pf.reasoning_effort || "") === v ? " selected" : ""}>${esc(
            v === "" ? "不设" : v
          )}</option>`
      )
      .join("");
    const providerForm = WRITE
        ? `<h2>${editingP ? `编辑供应商「${esc(provEdit)}」` : "新增模型供应商"}（写 config.toml，自动备份 .bak）</h2>` +
          `<div class="form-grid">` +
          `<label>名称<input id="pf-name" placeholder="如 qwen4-35b" autocomplete="off"${editingP ? " disabled" : ""}></label>` +
          `<label>接口 api_base<input id="pf-base" placeholder="http://127.0.0.1:8083/v1" autocomplete="off"></label>` +
          `<label>模型名<input id="pf-model" placeholder="qwen4-35b-a3b" autocomplete="off"></label>` +
          `</div>` +
          `<div class="form-grid">` +
          `<label>api_key<input id="pf-key" type="password" placeholder="${
            editingP ? (editingP.has_key ? "留空 = 保留现有 key" : "无 key（本地模型可留空）") : "本地模型可留空"
          }" autocomplete="off"></label>` +
          `<label>思考强度<select id="pf-eff">${pfEffOpts}</select></label>` +
          `<label>tier<input id="pf-tier" placeholder="可选" autocomplete="off"></label>` +
          `<label class="chk"><input id="pf-web" type="checkbox"${pf.web_tools ? " checked" : ""}> 服务端联网工具</label>` +
          `</div>` +
          `<div class="row"><button id="pf-save">${editingP ? "保存修改" : "新增供应商"}</button>` +
          (editingP ? `<button id="pf-cancel">取消编辑</button>` : "") +
          `</div>`
        : "";
    const modelHtml =
      `<h2>模型切换</h2>` +
      `<div class="cards">` +
      `<div class="card wide"><div class="k">当前生效</div><div class="v small">${esc(m.model)} @ ${esc(
        m.api_base
      )}</div></div>` +
      `<div class="card wide"><div class="k">配置默认</div><div class="v small">${esc(m.config_model)} @ ${esc(
        m.config_api_base
      )}</div></div>` +
      `</div>` +
      `<div class="mem-item">${ov}（切换后新对话立即生效）</div>` +
      (provRows
        ? `<div class="table-scroll"><table><tr><th>供应商</th><th>模型</th><th>接口</th><th>思考强度</th><th></th></tr>${provRows}</table></div>`
        : '<div class="empty">config.toml 里没配 [[model.providers]]</div>') +
      `<div class="row">` +
      `<label>思考强度（当前生效：<b>${esc(m.reasoning_effort || "未指定（服务器默认）")}</b>）` +
      (WRITE
        ? `<select id="mdl-eff">${effortOpts}</select>`
        : `<span class="dim">${esc(m.reasoning_effort || "服务器默认")}</span>`) +
      `</label>` +
      `</div>` +
      `<div class="row">` +
      `<input id="mdl-arg" placeholder="手动输入模型名或供应商名" autocomplete="off">` +
      wbtn("mdl-set", `data-arg="" id="mdl-set-btn"`, "切换") +
      wbtn("mdl-reset", "", "恢复默认（reset）") +
      (!WRITE ? '<span class="dim">只读模式：加 --allow-write 才能切换</span>' : "") +
      `</div>` +
      providerForm;
    // --- 审批白名单 ---
    const toolRows = (ap.tools || [])
      .map(
        (t) =>
          `<tr><td class="mono">${esc(t.tool)}</td><td class="dim">${fmtTime(t.ts)}</td><td>${wbtn(
            "ap-allow-rm",
            `data-tool="${esc(t.tool)}"`,
            "移除"
          )}</td></tr>`
      )
      .join("");
    const ruleRows = (ap.rules || [])
      .map(
        (r) =>
          `<tr><td class="mono">${esc(r.key)}</td><td class="dim">${esc(r.reason)}</td><td class="dim">${fmtTime(
            r.ts
          )}</td><td>${wbtn("ap-rule-rm", `data-key="${esc(r.key)}"`, "移除")}</td></tr>`
      )
      .join("");
    const apprHtml =
      `<h2>审批白名单（工具，approve_allow）</h2>` +
      `<div class="table-scroll"><table><tr><th>工具</th><th>加入时间</th><th></th></tr>${
        toolRows || '<tr><td colspan="3" class="empty">（空）</td></tr>'
      }</table></div>` +
      `<h2>审批白名单（规则，approve_rule_allow）</h2>` +
      `<div class="table-scroll"><table><tr><th>规则 key</th><th>原因</th><th>加入时间</th><th></th></tr>${
        ruleRows || '<tr><td colspan="4" class="empty">（空）</td></tr>'
      }</table></div>` +
      `<h2>execpolicy.rules（命令审批策略，改文件即时生效）</h2>` +
      `<textarea id="ap-rules" class="edit-area mono" rows="8"></textarea>` +
      `<div class="row">${wbtn("ap-save", "", "保存 rules（自动备份 .bak）")}<span class="dim mono">${esc(
        ap.rules_path || ""
      )}</span></div>`;
    // --- 扩展 ---
    const skRows = (ex.skills || [])
      .map(
        (x) =>
          `<tr><td class="mono${x.enabled ? "" : " dim"}">${esc(x.category ? x.category + "/" : "")}${esc(
            x.name
          )}</td><td>${x.enabled ? "✅ 启用" : "⛔ 停用"}</td><td class="dim">${esc(x.description)}</td><td>${wbtn(
            "ext-toggle",
            `data-kind="skill" data-name="${esc(x.name)}" data-en="${x.enabled ? "0" : "1"}"`,
            x.enabled ? "停用" : "启用"
          )}</td></tr>`
      )
      .join("");
    const pgRows = (ex.plugins || [])
      .map(
        (x) =>
          `<tr><td class="mono${x.enabled ? "" : " dim"}">${esc(x.name)}</td><td>${
            x.enabled ? "✅ 启用" : "⛔ 停用"
          }</td><td>${wbtn(
            "ext-toggle",
            `data-kind="plugin" data-name="${esc(x.name)}" data-en="${x.enabled ? "0" : "1"}"`,
            x.enabled ? "停用" : "启用"
          )}</td></tr>`
      )
      .join("");
    // --- 工具（启停 + 环境可用性） ---
    const SRC_ZH = { native: "内置", json: "JSON", mcp: "MCP" };
    const tlRows = (tl.tools || [])
      .map((t) => {
        const av =
          t.available === true
            ? "✅ 可用"
            : t.available === false
            ? `⚠️ 不可用<span class="dim">：${esc(t.reason || "")}</span>`
            : `<span class="dim">${esc(t.reason || "未知")}</span>`;
        return `<tr><td class="mono${t.enabled ? "" : " dim"}">${esc(t.name)}</td><td class="dim">${esc(
          SRC_ZH[t.source] || "—"
        )}</td><td>${t.enabled ? "✅ 启用" : "⛔ 停用"}</td><td>${
          t.enabled ? av : `<span class="dim">${esc(t.reason || "已停用")}</span>`
        }</td><td class="dim">${esc(
          (t.description || "").slice(0, 80)
        )}</td><td>${wbtn(
          "tool-toggle",
          `data-name="${esc(t.name)}" data-en="${t.enabled ? "0" : "1"}"`,
          t.enabled ? "停用" : "启用"
        )}</td></tr>`;
      })
      .join("");
    const extHtml =
      `<h2>工具（停用 = 写入 tools/.disabled，模型不再看到；下一轮对话生效）</h2>` +
      `<div class="table-scroll"><table class="tool-tbl"><tr><th>工具</th><th>来源</th><th>状态</th><th>环境</th><th>描述</th><th></th></tr>${
        tlRows || '<tr><td colspan="6" class="empty">（暂无工具）</td></tr>'
      }</table></div>` +
      (tl.disabled_file ? `<div class="mem-item dim mono">${esc(tl.disabled_file)}</div>` : "") +
      `<h2>技能（停用 = 重命名 .md → .md.disabled，模型索引不再收录）</h2>` +
      `<div class="table-scroll"><table><tr><th>技能</th><th>状态</th><th>描述</th><th></th></tr>${
        skRows || '<tr><td colspan="4" class="empty">（暂无技能）</td></tr>'
      }</table></div>` +
      `<h2>插件（停用 = 写 disabled 标记文件）</h2>` +
      `<div class="table-scroll"><table><tr><th>插件</th><th>状态</th><th></th></tr>${
        pgRows || '<tr><td colspan="3" class="empty">（暂无插件）</td></tr>'
      }</table></div>`;
    // --- 运维 ---
    const svcRows = (st.services || [])
      .map(
        (sv) =>
          `<tr><td class="mono">${esc(sv.unit)}</td><td>${sv.running ? "✅ 运行中" : "⚠️ 未运行"}</td><td class="dim">${esc(
            sv.state || ""
          )}</td><td>${wbtn("svc-restart", `data-unit="${esc(sv.unit)}"`, "重启")}</td></tr>`
      )
      .join("");
    const opsHtml =
      `<h2>服务</h2>` +
      `<div class="table-scroll"><table><tr><th>unit</th><th>状态</th><th>systemd</th><th></th></tr>${
        svcRows || '<tr><td colspan="4" class="empty">（未安装任何 lyzbot user unit）</td></tr>'
      }</table></div>` +
      `<h2>自检（lyzbot doctor）</h2>` +
      `<div class="row"><button id="doc-run">运行 doctor</button></div>` +
      `<pre id="doc-out" class="hidden"></pre>`;

    root.innerHTML = modelHtml + apprHtml + extHtml + opsHtml;
    $("ap-rules").value = ap.rules_file || "";
    if (WRITE && $("pf-name")) {
      $("pf-name").value = pf.name || "";
      $("pf-base").value = pf.api_base || "";
      $("pf-model").value = pf.model || "";
      $("pf-tier").value = pf.tier || "";
    }
    // 事件
    const guard = async (fn) => {
      try {
        await fn();
        loadSettings().catch(() => {});
      } catch (e) {
        toast(String(e));
      }
    };
    const effSel = $("mdl-eff");
    if (effSel)
      effSel.addEventListener("change", () =>
        guard(async () => {
          const r = await post("/api/model/effort", { effort: effSel.value });
          toast(r.message || "思考强度已更新");
        })
      );
    document.querySelectorAll(".pf-edit").forEach((b) =>
      b.addEventListener("click", () => {
        provEdit = b.dataset.name;
        loadSettings().catch(() => {});
      })
    );
    document.querySelectorAll(".pf-rm").forEach((b) =>
      b.addEventListener("click", () => {
        if (!confirm(`从 config.toml 删除供应商「${b.dataset.name}」？`)) return;
        guard(async () => {
          const r = await post("/api/model/provider/rm", { name: b.dataset.name });
          if (provEdit === b.dataset.name) provEdit = null;
          toast(r.message || "已删除");
        });
      })
    );
    if (WRITE && $("pf-save")) {
      $("pf-save").addEventListener("click", () => {
        const body = {
          name: $("pf-name").value.trim(),
          api_base: $("pf-base").value.trim(),
          api_key: $("pf-key").value,
          model: $("pf-model").value.trim(),
          reasoning_effort: $("pf-eff").value,
          tier: $("pf-tier").value.trim(),
          web_tools: $("pf-web").checked,
        };
        if (!body.name || !body.api_base || !body.model) return toast("名称 / 接口 / 模型名必填");
        guard(async () => {
          const r = await post("/api/model/provider", body);
          provEdit = null;
          toast(r.message || "已保存");
        });
      });
      if ($("pf-cancel"))
        $("pf-cancel").addEventListener("click", () => {
          provEdit = null;
          loadSettings().catch(() => {});
        });
    }
    document.querySelectorAll(".mdl-set").forEach((b) =>
      b.addEventListener("click", () => {
        const arg = b.id === "mdl-set-btn" ? $("mdl-arg").value.trim() : b.dataset.arg;
        if (!arg) return toast("输入模型名或供应商名");
        guard(async () => {
          const r = await post("/api/model", { arg });
          toast(r.message || "已切换");
        });
      })
    );
    const mr = document.querySelector(".mdl-reset");
    if (mr)
      mr.addEventListener("click", () =>
        guard(async () => {
          const r = await post("/api/model", { arg: "reset" });
          toast(r.message || "已恢复默认");
        })
      );
    document.querySelectorAll(".ap-allow-rm").forEach((b) =>
      b.addEventListener("click", () =>
        guard(async () => {
          await post("/api/approvals/allow/rm", { tool: b.dataset.tool });
          toast(`已移除工具白名单：${b.dataset.tool}`);
        })
      )
    );
    document.querySelectorAll(".ap-rule-rm").forEach((b) =>
      b.addEventListener("click", () =>
        guard(async () => {
          await post("/api/approvals/rule/rm", { key: b.dataset.key });
          toast(`已移除规则白名单：${b.dataset.key}`);
        })
      )
    );
    const as = document.querySelector(".ap-save");
    if (as)
      as.addEventListener("click", () =>
        guard(async () => {
          await post("/api/approvals/rules", { content: $("ap-rules").value });
          toast("execpolicy.rules 已保存（即时生效）");
        })
      );
    document.querySelectorAll(".tool-toggle").forEach((b) =>
      b.addEventListener("click", () => {
        const en = b.dataset.en === "1";
        guard(async () => {
          const r = await post("/api/tools/toggle", { name: b.dataset.name, enabled: en });
          toast(`工具「${b.dataset.name}」已${en ? "启用" : "停用"}`);
        });
      })
    );
    document.querySelectorAll(".ext-toggle").forEach((b) =>
      b.addEventListener("click", () => {
        const en = b.dataset.en === "1";
        guard(async () => {
          const kind = b.dataset.kind === "plugin" ? "plugins" : "skills";
          await post(`/api/${kind}/toggle`, { name: b.dataset.name, enabled: en });
          toast(`${b.dataset.kind === "plugin" ? "插件" : "技能"}「${b.dataset.name}」已${en ? "启用" : "停用"}`);
        });
      })
    );
    document.querySelectorAll(".svc-restart").forEach((b) =>
      b.addEventListener("click", () => {
        if (!confirm(`重启服务 ${b.dataset.unit}？（该服务的会话会短暂中断）`)) return;
        guard(async () => {
          const r = await post("/api/service/restart", { unit: b.dataset.unit });
          toast(r.message || "已重启");
        });
      })
    );
    const dr = $("doc-run");
    if (dr)
      dr.addEventListener("click", async () => {
        const out = $("doc-out");
        out.classList.remove("hidden");
        out.textContent = "运行中…";
        try {
          const r = await api("/api/doctor");
          out.textContent = r.output || "（无输出）";
        } catch (e) {
          out.textContent = "失败：" + e;
        }
      });
  }

  // ---------------- 记忆 ----------------
  async function loadMemory() {
    await ensureStatus().catch(() => {});
    const d = await api("/api/memory");
    const mems = d.memories || [];
    const group = (store) =>
      mems
        .filter((m) => m.store === store)
        .map(
          (m) =>
            `<div class="mem-item" data-id="${esc(m.id)}"><span class="mem-text">${esc(m.content)}</span>` +
            (WRITE ? `<button class="mini mem-edit" data-id="${esc(m.id)}">✏️ 编辑</button>` : "") +
            `</div>`
        )
        .join("") || '<div class="empty">（暂无记录）</div>';
    $("mem-list").innerHTML =
      `<h2>助手笔记（memory）</h2>${group("memory")}<h2>用户画像（user）</h2>${group("user")}`;
    // 编辑：把内容换成 textarea + 保存/取消
    document.querySelectorAll(".mem-edit").forEach((b) =>
      b.addEventListener("click", () => {
        const item = b.closest(".mem-item");
        const id = b.dataset.id;
        const cur = item.querySelector(".mem-text").textContent;
        item.innerHTML = "";
        const ta = document.createElement("textarea");
        ta.className = "edit-area";
        ta.value = cur;
        const save = document.createElement("button");
        save.className = "mini";
        save.textContent = "保存";
        const cancel = document.createElement("button");
        cancel.className = "mini";
        cancel.textContent = "取消";
        item.appendChild(ta);
        item.appendChild(save);
        item.appendChild(cancel);
        save.addEventListener("click", async () => {
          try {
            await post(`/api/memory/${id}`, { content: ta.value });
            toast("已保存 #" + id);
            loadMemory();
          } catch (e) {
            toast(String(e));
          }
        });
        cancel.addEventListener("click", () => loadMemory().catch(() => {}));
      })
    );
  }

  // ---------------- 子代理 ----------------
  async function loadSubagents() {
    const d = await api("/api/subagents");
    const stText = (st) =>
      st === "running" ? "⏳ 运行中" : st === "done" ? "✅ 已完成" : "⛔ " + esc(st);
    const rows = (d.subagents || [])
      .map(
        (s) =>
          `<tr><td class="mono">${esc(s.id)}</td><td class="mono">${esc(s.session)}</td><td>${stText(
            s.state
          )}</td><td>${fmtTime(s.updated_at)}</td><td class="dim">${esc(s.goal)}</td><td class="dim">${esc(
            s.result
          )}</td></tr>`
      )
      .join("");
    $("sub-list").innerHTML = `<table><tr><th>编号</th><th>会话</th><th>状态</th><th>更新时间</th><th>目标</th><th>结果</th></tr>${
      rows || '<tr><td colspan="6" class="empty">（暂无子代理记录）</td></tr>'
    }</table>`;
  }

  // ---------------- 踩坑（incidents） ----------------
  async function loadIncidents() {
    const days = $("inc-days").value;
    const [d, ld] = await Promise.all([
      api(`/api/incidents?days=${encodeURIComponent(days)}&limit=200`),
      api(`/api/lessons?days=${encodeURIComponent(days)}&limit=200`).catch(() => null),
    ]);
    renderLessons(ld);
    const gs = (d && d.groups) || [];
    $("inc-summary").textContent = `${d && d.node ? d.node : ""} · 版本 ${(d && d.version) || "-"} · ${d.total || 0} 条 / ${d.uniq || 0} 个指纹（近 ${d.days == 0 ? "全部" : d.days + " 天"}）`;
    if (!gs.length) {
      $("inc-list").innerHTML = '<div class="empty">（没有故障记录）</div>';
      return;
    }
    const rows = gs
      .map(
        (g) =>
          `<tr><td>${esc(g.count)}</td><td>${esc(g.kind)}</td><td>${esc((g.roles || []).join(","))}</td><td class="mono">${esc(
            g.fingerprint
          )}</td><td class="dim">${fmtTime(g.last_ts)}</td><td style="white-space:normal;word-break:break-all">${esc(
            (g.summary || "").slice(0, 200)
          )}</td></tr>`
      )
      .join("");
    $("inc-list").innerHTML = `<table><tr><th>次数</th><th>类型</th><th>角色</th><th>指纹</th><th>最近</th><th>样例</th></tr>${
      rows || '<tr><td colspan="6" class="empty">（无）</td></tr>'
    }</table>`;
  }

  function renderLessons(ld) {
    const ls = (ld && ld.lessons) || [];
    if (!ld) {
      $("inc-lessons-summary").textContent = "";
      $("inc-lessons-list").innerHTML = '<div class="empty">（无法获取经验教训）</div>';
      return;
    }
    const c = ld.counts || {};
    $("inc-lessons-summary").textContent = `${ld.node || ""} · 共 ${ld.total || 0} 条（open ${c.open || 0} / fixed ${
      c.fixed || 0
    } / workaround ${c.workaround || 0} / wontfix ${c.wontfix || 0}）`;
    if (!ls.length) {
      $("inc-lessons-list").innerHTML = '<div class="empty">（没有经验记录）</div>';
      return;
    }
    const rows = ls
      .map((l) => {
        const sev = l.severity === "high" ? "🔴" : l.severity === "low" ? "⚪" : "🟠";
        const st = l.status === "fixed" ? "✅" : l.status === "workaround" ? "🩹" : l.status === "wontfix" ? "🚫" : "❗";
        const body = [
          ["现象", l.symptom],
          ["经过", l.process],
          ["根因", l.root_cause],
          ["修法", l.fix],
        ]
          .filter(([, v]) => v && v.trim())
          .map(([k, v]) => `<div style="margin:4px 0"><b>${k}：</b><br>${esc(v).replace(/\n/g, "<br>")}</div>`)
          .join("");
        const meta = [
          l.tags && l.tags.length ? `标签: ${esc(l.tags.join(", "))}` : "",
          l.fingerprint ? `指纹: <span class="mono">${esc(l.fingerprint)}</span>` : "",
          (l.nodes && l.nodes.length ? l.nodes : [l.node]).filter(Boolean).join(",") ? `节点: ${esc((l.nodes && l.nodes.length ? l.nodes : [l.node]).join(","))}` : "",
        ]
          .filter(Boolean)
          .join(" · ");
        const btnLabel = { fixed: "✅ 标已修复", workaround: "🩹 临时绕过", wontfix: "🚫 不做", open: "❗ 重开" };
        const btns = WRITE
          ? `<div style="margin-top:4px">${["fixed", "workaround", "wontfix", "open"]
              .filter((x) => x !== l.status)
              .map((x) => `<button class="ls-btn" data-ls-id="${esc(l.id)}" data-ls-status="${x}">${btnLabel[x]}</button>`)
              .join(" ")}</div>`
          : "";
        return `<tr><td>${st} ${esc(l.status)}<br>${sev} ${esc(l.severity)}${btns}</td><td>${esc(l.title)}</td><td class="dim" style="white-space:normal">${meta}</td><td class="dim">${fmtTime(l.updated_ts)}</td></tr>
        <tr><td colspan="4" style="white-space:normal"><details><summary>展开经过/分析</summary>${body || '<span class="dim">（无正文）</span>'}</details></td></tr>`;
      })
      .join("");
    $("inc-lessons-list").innerHTML = `<table><tr><th>状态</th><th>标题</th><th>标签/指纹/节点</th><th>更新</th></tr>${rows}</table>`;
    $("inc-lessons-list")
      .querySelectorAll("button.ls-btn")
      .forEach((b) =>
        b.addEventListener("click", async () => {
          try {
            await post(`/api/lessons/${encodeURIComponent(b.dataset.lsId)}`, { status: b.dataset.lsStatus });
            toast(`lesson 已更新为 ${b.dataset.lsStatus}`);
            await loadIncidents();
          } catch (e) {
            toast(String(e));
          }
        })
      );
  }

  async function exportIncidents() {
    const days = $("inc-days").value;
    const r = await fetch(`/api/incidents/export?days=${encodeURIComponent(days)}`, {
      credentials: "same-origin",
      headers: { "X-Requested-With": "lyzbot-dashboard" },
    });
    const text = await r.text();
    if (!r.ok) throw new Error(text);
    const data = JSON.parse(text);
    const blob = new Blob([JSON.stringify(data, null, 2)], { type: "application/json" });
    const d = new Date();
    const p = (n) => String(n).padStart(2, "0");
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = `lyzbot-incidents-${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}.json`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(a.href), 5000);
    const ns = data.nodes || [];
    const nl = (data.lessons && data.lessons.merged) || [];
    toast(`已导出：${(data.merged || []).length} 个指纹 + ${nl.length} 条经验教训 / ${ns.length} 个节点（${ns.filter((x) => x.ok).length} 成功）`);
  }

  // ---------------- 日志 ----------------
  async function loadLogs() {
    const unit = $("log-unit").value;
    const lines = $("log-lines").value;
    const txt = await api(`/api/logs?unit=${encodeURIComponent(unit)}&lines=${encodeURIComponent(lines)}`);
    $("log-out").textContent = typeof txt === "string" ? txt : JSON.stringify(txt, null, 2);
  }

  // ---------------- 节点切换（联机只读） ----------------
  let nodesInit = false;
  let nodeList = [];
  let refreshNodesQuiet = null;

  // 选项标签：多跳（经 a→b）、主机名、同名别名附 id 前 6 位
  function nodeLabel(n, nameCount) {
    let label = n.chain && n.chain.includes(":") ? `${n.name}（经 ${n.chain.split(":").slice(0, -1).join("→")}）` : n.name;
    if (n.host) label += ` · ${n.host}`;
    if (n.id && nameCount[n.name] > 1) label += ` · ${String(n.id).slice(0, 6)}`;
    return label;
  }

  // 本机标签：「本机 · 别名 · 主机名」去重（别名常等于主机名）
  function localNodeLabel(n) {
    return Array.from(new Set(["本机", n.alias, n.host].filter(Boolean))).join(" · ");
  }

  function renderNodeOptions(sel, list, value) {
    const nameCount = {};
    list.forEach((n) => {
      if (!n.local) nameCount[n.name] = (nameCount[n.name] || 0) + 1;
    });
    sel.innerHTML = list
      .map((n) =>
        n.local
          ? `<option value="">${esc(localNodeLabel(n))}</option>`
          : `<option value="${esc(n.chain || n.name)}">${esc(nodeLabel(n, nameCount))}</option>`
      )
      .join("");
    sel.value = value || "";
    renderNodeSheet(list, sel.value);
    return sel.value === (value || "");
  }

  // 节点选择弹层：手机原生 <select> 难操作 → 底部大按钮列表（隐藏 select 只存状态）
  function renderNodeSheet(list, cur) {
    const nameCount = {};
    list.forEach((n) => {
      if (!n.local) nameCount[n.name] = (nameCount[n.name] || 0) + 1;
    });
    const labelFor = (n) => (n.local ? localNodeLabel(n) : nodeLabel(n, nameCount));
    const box = $("node-sheet-list");
    if (box) {
      box.innerHTML = list
        .map((n) => {
          const val = n.local ? "" : n.chain || n.name;
          const sub = n.local
            ? "dashboard 所在节点（同进程，可写）"
            : (n.link ? "组网链路 · 远程只读" : "HTTP 只读") + (n.peer ? ` · ${n.peer}` : "");
          return `<button type="button" class="sheet-row${val === cur ? " sel" : ""}" data-node-val="${esc(val)}">` +
            `<span class="sr-main"><span class="sr-name">${esc(labelFor(n))}</span>` +
            `<span class="sr-sub">${esc(sub)}</span></span>` +
            `<span class="sr-check">${val === cur ? "✓" : ""}</span></button>`;
        })
        .join("");
    }
    const btnLabel = $("node-btn-label");
    if (btnLabel) {
      const curN = list.find((n) => (n.local ? "" : n.chain || n.name) === cur);
      btnLabel.textContent = curN ? labelFor(curN) : "本机";
    }
  }

  function openNodeSheet() {
    if (nodeList.length <= 1) return;
    renderNodeSheet(nodeList, CUR_NODE);
    $("node-sheet").classList.remove("hidden");
    const btn = $("node-btn");
    if (btn) btn.setAttribute("aria-expanded", "true");
    if (refreshNodesQuiet) refreshNodesQuiet();
  }

  function closeNodeSheet() {
    $("node-sheet").classList.add("hidden");
    const btn = $("node-btn");
    if (btn) btn.setAttribute("aria-expanded", "false");
  }

  function nodeDisplay(val) {
    const n = nodeList.find((x) => !x.local && (x.chain || x.name) === val);
    return n ? (n.host ? `${n.name}（${n.host}）` : n.name) : val;
  }

  function updateRemoteBanner() {
    const b = $("remote-banner");
    if (!CUR_NODE) {
      b.classList.add("hidden");
      return;
    }
    $("remote-banner-text").textContent = `👀 正在查看远程节点「${nodeDisplay(CUR_NODE)}」——只读（不能暂停/改配置/改记忆）；「节点对话」会直接和该节点对话`;
    b.classList.remove("hidden");
  }

  function applyNode(val, opts) {
    CUR_NODE = val || "";
    // 换节点 = 换对话对象：先在跑的对话关掉
    if (chatCid) chatCloseStream();
    try {
      sessionStorage.setItem("lyzbot_node", CUR_NODE);
    } catch (e) {}
    // 换节点：配置档选择跟着节点走（按节点各自的 localStorage 记忆；远程只读、远端开 --all 才有得选）
    CUR_PROFILE = "";
    const stn = profStored();
    if (stn && stn !== "default") CUR_PROFILE = stn;
    NODE_PROFILES = null;
    $("profile-wrap").classList.add("hidden");
    loadedTabs = {}; // 换节点后所有标签重新拉
    curSession = null;
    $("sess-view").classList.add("hidden");
    $("sess-list").classList.remove("hidden");
    updateRemoteBanner();
    renderNodesProfiles().catch(() => {});
    const selSync = $("node-sel");
    if (selSync && selSync.value !== CUR_NODE) selSync.value = CUR_NODE;
    if (nodeList.length > 1) renderNodeSheet(nodeList, CUR_NODE);
    if (!opts || !opts.silent) {
      toast(CUR_NODE ? `已切换到远程节点「${nodeDisplay(CUR_NODE)}」（只读）` : "已切回本机");
    }
    showTab(curTab);
    loadStatus().catch(() => {});
    restartSSE();
    if (CUR_NODE) {
      fetchNodeProfiles()
        .then(() => {
          if (!CUR_NODE || ensureProfValid()) return;
          renderProfileSelector();
        })
        .catch(() => {});
    }
  }

  async function initNodes() {
    if (nodesInit) return;
    nodesInit = true;
    try {
      const d = await api("/api/nodes?tree=1"); // 多跳展开（有 cluster_token 时）
      nodeList = d.nodes || [];
      renderNodesProfiles().catch(() => {});
    } catch (e) {
      return;
    }
    if (nodeList.length <= 1) return; // 没配远端节点不显示选择器
    const sel = $("node-sel");
    // 恢复上次所选节点：hash #node=... 优先，其次 sessionStorage（刷新页面不丢）
    let want = "";
    const hm = location.hash.match(/node=([A-Za-z0-9_%:.\-]+)/);
    if (hm) {
      try {
        want = decodeURIComponent(hm[1]);
      } catch (e) {
        want = hm[1];
      }
    }
    if (!want) {
      try {
        want = sessionStorage.getItem("lyzbot_node") || "";
      } catch (e) {}
    }
    if (want && !nodeList.some((n) => !n.local && (n.chain || n.name) === want)) want = "";
    renderNodeOptions(sel, nodeList, want);
    $("node-wrap").classList.remove("hidden");
    sel.addEventListener("change", () => applyNode(sel.value));
    // 每次打开节点弹层时静默刷新一次列表：新上线节点立即出现；当前远程节点下线自动退回本机。
    // 弹层是自绘 DOM，重绘不会像原生 <select> 那样把选择器重开（旧「切完节点又弹下拉框」问题不复存在）。
    refreshNodesQuiet = async () => {
      try {
        const d = await api("/api/nodes?tree=1");
        if (!d.nodes || d.nodes.length <= 1) return;
        const cur = CUR_NODE;
        const changed = JSON.stringify(d.nodes) !== JSON.stringify(nodeList);
        nodeList = d.nodes;
        if (changed) {
          renderNodeOptions(sel, nodeList, cur);
          renderNodesProfiles().catch(() => {});
        } else renderNodeSheet(nodeList, cur);
        if (cur && !nodeList.some((n) => !n.local && (n.chain || n.name) === cur)) {
          applyNode("");
        }
      } catch (e) {}
    };
    $("node-btn").addEventListener("click", openNodeSheet);
    $("node-sheet-close").addEventListener("click", closeNodeSheet);
    $("node-sheet").addEventListener("click", (e) => {
      if (e.target === $("node-sheet")) {
        closeNodeSheet();
        return;
      }
      const row = e.target.closest(".sheet-row");
      if (!row) return;
      const val = row.getAttribute("data-node-val") || "";
      closeNodeSheet();
      if (val !== CUR_NODE) {
        sel.value = val;
        applyNode(val);
      }
    });
    document.addEventListener("keydown", (e) => {
      if (e.key === "Escape" && !$("node-sheet").classList.contains("hidden")) closeNodeSheet();
    });
    if (want) {
      CUR_NODE = want;
      updateRemoteBanner();
      loadedTabs = {};
      showTab(curTab);
      restartSSE();
    }
  }

  // ---------------- 配置档切换（--all；远程节点按远端 --all 只读展示） ----------------
  let PROFILE_DATA = null; // 本机（--all）：管理表 + 选择器数据
  let NODE_PROFILES = null; // 远程节点：只读列表
  let profListenerBound = false;

  function profKey() {
    return "lyzbot_profile" + (CUR_NODE ? ":" + CUR_NODE : "");
  }
  function profStored() {
    try {
      return localStorage.getItem(profKey()) || "";
    } catch (e) {
      return "";
    }
  }
  function profStore(v) {
    try {
      localStorage.setItem(profKey(), v);
    } catch (e) {}
  }
  function currentProfList() {
    if (CUR_NODE) return (NODE_PROFILES && NODE_PROFILES.profiles) || [];
    if (!ALL || !PROFILE_DATA) return [];
    return PROFILE_DATA.profiles || [];
  }

  function renderProfileSelector() {
    const sel = $("profile-sel");
    const wrap = $("profile-wrap");
    const list = currentProfList();
    if (list.length <= 1) {
      wrap.classList.add("hidden");
      sel.innerHTML = "";
      return;
    }
    const cur = CUR_PROFILE || "default";
    sel.innerHTML = list
      .map((p) => {
        const nm = p.display_name && p.display_name !== p.name ? `${p.display_name} (${p.name})` : p.name;
        const bits = [`${p.messages ?? "?"} 条`];
        if (p.base_dir) bits.push("基目录");
        if (p.running) bits.push("▶ 运行中");
        if (p.paused) bits.push("已暂停");
        return `<option value="${esc(p.name)}"${p.name === cur ? " selected" : ""}>${esc(nm)}（${bits.join(
          " · "
        )}）</option>`;
      })
      .join("");
    wrap.classList.remove("hidden");
    if (!profListenerBound) {
      profListenerBound = true;
      sel.addEventListener("change", () => {
        CUR_PROFILE = sel.value === "default" ? "" : sel.value;
        profStore(sel.value);
        loadedTabs = {}; // 切配置档后所有标签重新拉
        curSession = null;
        $("sess-view").classList.add("hidden");
        $("sess-list").classList.remove("hidden");
        showTab(curTab);
        loadStatus().catch(() => {});
        restartSSE();
      });
    }
  }

  // 当前选中的配置档在当前视图（本机/远程）里已不存在（被删/改名）→ 回退 default 并重拉
  function ensureProfValid() {
    const list = currentProfList();
    if (CUR_PROFILE && list.length && !list.some((p) => p.name === CUR_PROFILE)) {
      CUR_PROFILE = "";
      profStore("default");
      loadedTabs = {};
      showTab(curTab);
      restartSSE();
      return true;
    }
    return false;
  }

  async function fetchNodeProfiles() {
    if (!CUR_NODE) {
      NODE_PROFILES = null;
      return;
    }
    try {
      // 不带当前 profile 参数：拿的是该节点完整的 profile 清单（远端未开 --all 时只有它当前那个）
      const r = await fetch(`/api/profiles?node=${encodeURIComponent(CUR_NODE)}`, { credentials: "same-origin" });
      NODE_PROFILES = r.ok ? await r.json() : null;
    } catch (e) {
      NODE_PROFILES = null;
    }
  }

  // 本机（--all）配置档数据：横幅 + 管理表 + 选择器；并恢复/校验 localStorage 记住的当前档
  async function loadLocalProfiles() {
    if (!ALL || CUR_NODE) return;
    let d;
    try {
      d = await api("/api/profiles");
    } catch (e) {
      return;
    }
    PROFILE_DATA = d;
    const notes = [];
    (d.unfinished || []).forEach((t) =>
      notes.push(`「${t}」上次删除未完成 —— 终端跑 lyzbot profile delete ${t} --yes 清理，或 profile create ${t} 覆盖重建`)
    );
    (d.warnings || []).forEach((w) => notes.push(w.replace(/^⚠️\s*/, "")));
    if (notes.length) {
      $("profile-banner-text").textContent = "⚠️ " + notes.join("；");
      $("profile-banner").classList.remove("hidden");
    } else {
      $("profile-banner").classList.add("hidden");
    }
    renderProfilesTable();
    const stored = profStored();
    const names = (d.profiles || []).map((p) => p.name);
    if (stored && stored !== "default" && names.includes(stored) && stored !== (CUR_PROFILE || "default")) {
      CUR_PROFILE = stored;
      loadedTabs = {};
      showTab(curTab);
      restartSSE();
      return; // showTab 会带新 CUR_PROFILE 重走 loadStatus
    }
    if (ensureProfValid()) return;
    renderProfileSelector();
  }

  // 各节点配置档聚合（只读概览：跨节点一次看全部 profile；管理表仅本机）
  async function renderNodesProfiles() {
    const el = $("nodes-profiles");
    const h = $("nodes-profiles-h");
    if (!el || !h) return;
    if (!ALL || CUR_NODE || nodeList.length <= 1) {
      el.innerHTML = "";
      h.classList.add("hidden");
      return;
    }
    const remotes = nodeList.filter((n) => !n.local);
    const rows = [];
    for (const n of remotes) {
      const chain = n.chain || n.name;
      const nm = n.alias ? `${n.alias} · ${n.host || chain}` : n.name || chain;
      try {
        const r = await fetch(`/api/profiles?node=${encodeURIComponent(chain)}`, { credentials: "same-origin" });
        if (!r.ok) throw new Error(String(r.status));
        const d = await r.json();
        const list = d.profiles || [];
        if (!list.length) {
          rows.push(`<tr><td>${esc(nm)}</td><td colspan="6" class="dim">（无配置档）</td></tr>`);
        }
        list.forEach((p) => {
          const label = p.display_name && p.display_name !== p.name ? `${p.display_name} (${p.name})` : p.name;
          rows.push(
            `<tr><td>${esc(nm)}</td><td>${esc(label)}</td><td>${esc(p.model || "-")}</td><td>${esc(
              (p.channels || []).map(chanZh).join(" ") || "-"
            )}</td><td>${p.messages ?? "?"}</td><td>${p.running ? "▶" : "-"}</td><td>${
              p.paused ? "⏸ 已暂停" : "正常"
            }</td></tr>`
          );
        });
      } catch (e) {
        rows.push(`<tr><td>${esc(nm)}</td><td colspan="6" class="dim">连不上（${esc(String(e))}）</td></tr>`);
      }
    }
    h.classList.remove("hidden");
    el.innerHTML = `<table><thead><tr><th>节点</th><th>配置档</th><th>模型</th><th>通道</th><th>消息</th><th>运行</th><th>状态</th></tr></thead><tbody>${rows.join("")}</tbody></table>`;
  }

  // ---------------- 配置档管理表（概览页，--all，本机） ----------------
  async function refreshProfiles() {
    if (!CUR_NODE) {
      try {
        PROFILE_DATA = await api("/api/profiles");
      } catch (e) {}
    } else {
      await fetchNodeProfiles();
    }
    renderProfilesTable();
    ensureProfValid();
    renderProfileSelector();
  }
  function renderProfilesTable() {
    const el = $("profiles-table");
    const h = $("profiles-h");
    if (!el || !h) return;
    if (!ALL || !PROFILE_DATA || CUR_NODE) {
      el.innerHTML = "";
      h.classList.add("hidden");
      return;
    }
    const d = PROFILE_DATA;
    const sticky = d.sticky || "default";
    const curName = CUR_PROFILE || "default";
    h.classList.remove("hidden");
    const rows = (d.profiles || [])
      .map((p) => {
        const nm = p.display_name && p.display_name !== p.name ? `${p.display_name} (${p.name})` : p.name;
        const tags = [];
        if (p.base_dir) tags.push("基目录（隐式）");
        if (p.name === sticky) tags.push("默认");
        if (p.name === curName) tags.push("当前");
        const acts = [];
        if (WRITE) {
          acts.push(
            p.paused
              ? `<button class="mini" data-act="resume" data-name="${esc(p.name)}">▶ 恢复</button>`
              : `<button class="mini" data-act="pause" data-name="${esc(p.name)}">⏸ 暂停</button>`
          );
          if (p.name !== sticky) {
            acts.push(`<button class="mini" data-act="use" data-name="${esc(p.name)}">设为默认</button>`);
          }
          acts.push(
            `<button class="mini" data-act="describe" data-name="${esc(p.name)}">说明</button>`
          );
          acts.push(`<button class="mini" data-act="export" data-name="${esc(p.name)}">导出</button>`);
          acts.push(
            `<button class="mini" data-act="rename" data-name="${esc(p.name)}">${
              p.name === "default" ? "改展示名" : "改名"
            }</button>`
          );
          if (p.name !== "default") {
            acts.push(`<button class="mini" data-act="delete" data-name="${esc(p.name)}">删除</button>`);
          }
        }
        return `<tr><td>${esc(nm)}${tags.length ? ` <span class="dim">${esc(tags.join(" · "))}</span>` : ""}${
          p.description ? ` <span class="dim prof-desc">${esc(p.description)}</span>` : ""
        }</td><td>${esc(p.model || "-")}</td><td>${esc((p.channels || []).map(chanZh).join(" ") || "-")}</td><td>${
          p.messages ?? "?"
        }</td><td>${p.skills ?? "?"}</td><td>${p.running ? "▶" : "-"}</td><td>${p.paused ? "⏸ 已暂停" : "正常"}</td><td>${
          p.db_size_mb != null ? p.db_size_mb.toFixed(2) + " MB" : "-"
        }</td><td>${acts.join(" ") || '<span class="dim">只读</span>'}</td></tr>`;
      })
      .join("");
    const newBtn = WRITE
      ? `<div class="prof-actions"><button class="mini" id="prof-new">＋ 新建配置档</button> <button class="mini" id="prof-import">导入档案</button></div>`
      : "";
    const aliases = (d.aliases || [])
      .map(
        (a) =>
          `<span class="alias-chip">${esc(a.alias)} → ${esc(a.profile)}${
            WRITE ? ` <button class="mini" data-act="alias-remove" data-name="${esc(a.alias)}">✕</button>` : ""
          }</span>`
      )
      .join(" ");
    const aliasBar = `<div class="prof-actions" id="prof-aliases"><span class="dim">命令别名：</span>${
      aliases || '<span class="dim">（无）</span>'
    }${WRITE ? ' <button class="mini" data-act="alias-add" data-name="">＋ 添加别名</button>' : ""}</div>`;
    el.innerHTML = `${newBtn}<table><thead><tr><th>名称</th><th>模型</th><th>通道</th><th>消息</th><th>技能</th><th>运行</th><th>状态</th><th>数据库</th><th>操作</th></tr></thead><tbody>${rows}</tbody></table>${aliasBar}`;
    renderNodesProfiles().catch(() => {});
  }
  $("profiles-table").addEventListener("click", async (ev) => {
    const bimp = ev.target.closest("#prof-import");
    if (bimp) {
      const path = prompt("要导入的 tar.gz 路径（dashboard 所在机器上的文件）");
      if (!path || !path.trim()) return;
      const name = prompt("导入成哪个 profile 名（留空=用档案里的名字）", "");
      if (name === null) return;
      try {
        const r = await postDirect("/api/profile/import", { path: path.trim(), name: (name || "").trim() });
        await refreshProfiles();
        toast("已导入：" + (r.lines && r.lines[0] ? r.lines[0] : "完成"));
      } catch (e) {
        toast(String(e));
      }
      return;
    }
    const bnew = ev.target.closest("#prof-new");
    if (bnew) {
      const name = prompt("新配置档名（字母数字_-，≤64）");
      if (!name || !name.trim()) return;
      const mode = prompt("模式：blank=空白 / clone=克隆（人设+技能） / clone_all=全量克隆（除会话历史）", "clone");
      if (!mode || !["blank", "clone", "clone_all"].includes(mode.trim())) {
        toast("模式只接受 blank / clone / clone_all");
        return;
      }
      let from = "default";
      let clone_channels = false;
      let no_credentials = false;
      if (mode.trim() !== "blank") {
        from = prompt("克隆来源 profile（空=default）", "default") || "default";
        clone_channels =
          (prompt("保留源配置档的通道凭据段？（y/N；保留会让两个 profile 抢同一个 bot）", "n") || "")
            .trim()
            .toLowerCase() === "y";
      } else {
        no_credentials =
          (prompt("清空 API key 等凭据（不继承模型密钥）？（y/N）", "n") || "").trim().toLowerCase() === "y";
      }
      try {
        const r = await postDirect("/api/profile/create", {
          name: name.trim(),
          mode: mode.trim(),
          from: from.trim(),
          clone_channels,
          no_credentials,
        });
        await refreshProfiles();
        toast(`已创建「${r.name}」`);
      } catch (e) {
        toast(String(e));
      }
      return;
    }
    const b = ev.target.closest("button[data-act]");
    if (!b) return;
    const act = b.dataset.act;
    const name = b.dataset.name;
    let followed = false;
    try {
      b.disabled = true;
      if (act === "pause") {
        await postDirect(`/api/pause?profile=${encodeURIComponent(name)}`, { reason: "dashboard 配置档管理" });
      } else if (act === "resume") {
        await postDirect(`/api/resume?profile=${encodeURIComponent(name)}`, {});
      } else if (act === "use") {
        await postDirect(`/api/profile/use`, { name });
      } else if (act === "describe") {
        const cur = ((PROFILE_DATA && PROFILE_DATA.profiles) || []).find((p) => p.name === name) || {};
        const text = prompt(`配置档「${name}」的说明（留空=清除）`, cur.description || "");
        if (text === null) return;
        await postDirect("/api/profile/describe", { name, text: text.trim() });
      } else if (act === "export") {
        const r = await postDirect("/api/profile/export", { name });
        if (r.b64) {
          const bin = atob(r.b64);
          const arr = new Uint8Array(bin.length);
          for (let i = 0; i < bin.length; i++) arr[i] = bin.charCodeAt(i);
          const blob = new Blob([arr], { type: "application/gzip" });
          const a = document.createElement("a");
          a.href = URL.createObjectURL(blob);
          a.download = r.file || `${name}.tar.gz`;
          document.body.appendChild(a);
          a.click();
          a.remove();
          setTimeout(() => URL.revokeObjectURL(a.href), 5000);
          toast(`已导出「${name}」→ 下载 ${r.file}`);
        } else {
          toast(`已导出到服务器：${r.path}（超过 8MB 未内嵌下载）`);
        }
        return;
      } else if (act === "alias-add") {
        const alias = prompt("别名（~/.local/bin/<别名>）");
        if (!alias || !alias.trim()) return;
        const prof = prompt("指向哪个 profile（空=default）", "default");
        if (prof === null) return;
        await postDirect("/api/profile/alias/add", { alias: alias.trim(), profile: prof.trim() || "default" });
        await refreshProfiles();
        toast(`已添加别名「${alias.trim()}」`);
        return;
      } else if (act === "alias-remove") {
        await postDirect("/api/profile/alias/remove", { alias: name });
        await refreshProfiles();
        toast(`已移除别名「${name}」`);
        return;
      } else if (act === "rename") {
        const to = prompt(
          name === "default" ? "默认配置档的展示名（canonical id 仍是 default）" : `把「${name}」改名为：`,
          name === "default" ? "" : name
        );
        if (!to || !to.trim() || to.trim() === name) return;
        await postDirect("/api/profile/rename", { from: name, to: to.trim() });
        if (CUR_PROFILE === name) {
          // 改名的正是当前选中的配置档：选择跟着走（默认档改名只改展示名，CUR_PROFILE 恒为空）
          CUR_PROFILE = to.trim();
          profStore(CUR_PROFILE);
          loadedTabs = {};
          followed = true;
        }
      } else if (act === "delete") {
        const c = prompt(
          `删除 profile「${name}」不可恢复（含会话数据库/记忆/cron/技能，引用它常驻服务会被停用删除）。\n输入 profile 名确认删除：`
        );
        if (c === null) return;
        if (c.trim() !== name) {
          toast("输入不匹配，已取消");
          return;
        }
        await postDirect("/api/profile/delete", { name, confirm: c.trim() });
      }
      await refreshProfiles();
      toast(
        act === "use"
          ? `已把「${name}」设为粘性默认`
          : act === "pause"
          ? `已暂停「${name}」`
          : act === "resume"
          ? `已恢复「${name}」`
          : act === "describe"
          ? `已更新「${name}」的说明`
          : act === "rename"
          ? `已改名「${name}」`
          : `已删除「${name}」`
      );
      if (!CUR_NODE) {
        loadStatus().catch(() => {});
        if (followed) showTab(curTab);
      }
    } catch (e) {
      toast(String(e));
    } finally {
      b.disabled = false;
    }
  });

  // ---------------- tabs ----------------
  const loaders = {
    overview: () => Promise.all([loadStatus(), loadSkillsTools(), Promise.resolve(renderProfilesTable())]),
    sessions: loadSessions,
    usage: loadUsage,
    cron: loadCron,
    memory: loadMemory,
    subagents: loadSubagents,
    incidents: loadIncidents,
    logs: loadLogs,
    settings: loadSettings,
    chat: loadChat,
  };
  let curTab = "overview";
  let loadedTabs = {};

  function showTab(name) {
    curTab = name;
    document.querySelectorAll("nav button").forEach((b) => b.classList.toggle("active", b.dataset.tab === name));
    document.querySelectorAll(".tab").forEach((s) => s.classList.toggle("active", s.id === "tab-" + name));
    if (!loadedTabs[name]) {
      loadedTabs[name] = true;
      loaders[name]().catch((e) => toast(String(e)));
    }
  }
  document.querySelectorAll("nav button").forEach((b) => b.addEventListener("click", () => showTab(b.dataset.tab)));

  // ---------------- 节点对话（远程对话通道：组网链路 chat 帧） ----------------
  let chatCid = null;
  let chatEs = null;
  let chatBusy = false;

  // 只带 profile，不带 node（POST 带 node 会被服务端当"只读联机"拒绝）
  function chatPath(path) {
    return CUR_PROFILE ? path + (path.includes("?") ? "&" : "?") + "profile=" + encodeURIComponent(CUR_PROFILE) : path;
  }
  async function chatPost(path, body) {
    const send = (extra) =>
      fetch(chatPath(path), {
        method: "POST",
        credentials: "same-origin",
        headers: Object.assign(
          { "Content-Type": "application/json", "X-Requested-With": "lyzbot-dashboard" },
          extra || {}
        ),
        body: JSON.stringify(body || {}),
      });
    let r = await send();
    let text = await r.text();
    let data;
    try { data = JSON.parse(text); } catch (e) { data = { error: text }; }
    if (r.status === 403 && data && typeof data.error === "string" && data.error.includes("X-TOTP")) {
      const code = prompt("写操作需要虚拟 MFA 验证码（6 位）");
      if (code && code.trim()) {
        r = await send({ "X-TOTP": code.trim() });
        text = await r.text();
        try { data = JSON.parse(text); } catch (e) { data = { error: text }; }
      }
    }
    if (!r.ok) throw new Error((data && data.error) || r.status);
    return data;
  }
  // markdown → HTML（安全：先整体转义，再做替换；支持 标题/代码块/列表/引用/表格/分隔线 + 行内 code/粗/斜/删/链接/换行）
  function mdToHtml(src) {
    const blocks = [];
    let s = String(src == null ? "" : src).replace(/\r\n?/g, "\n");
    // 围栏代码块先摘出来（占位符替换后再整体转义）
    s = s.replace(/```([^\n`]*)\n?([\s\S]*?)```/g, (m, lang, code) => {
      blocks.push(`<pre data-lang="${esc((lang || "").trim())}">${esc(code.replace(/\n$/, ""))}</pre>`);
      return "\n\u0000" + (blocks.length - 1) + "\u0000\n";
    });
    const inline = (t) =>
      t
        .replace(/`([^`\n]+)`/g, "<code>$1</code>")
        .replace(/\*\*([^*\n]+)\*\*/g, "<b>$1</b>")
        .replace(/~~([^~\n]+)~~/g, "<del>$1</del>")
        .replace(/\*([^*\s][^*\n]*?)\*/g, "<i>$1</i>")
        .replace(/\[([^\]\n]+)\]\((https?:\/\/[^\s)]+)\)/g, '<a href="$2" target="_blank" rel="noopener noreferrer">$1</a>');
    const lines = esc(s).split("\n");
    const sepRe = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;
    const cells = (line) => {
      let t = line.trim();
      if (t.startsWith("|")) t = t.slice(1);
      if (t.endsWith("|")) t = t.slice(0, -1);
      return t.split("|").map((c) => inline(c.trim()));
    };
    let out = "";
    let list = null;
    let para = [];
    let tbl = [];
    const flushPara = () => {
      if (para.length) { out += "<p>" + para.join("<br>") + "</p>"; para = []; }
    };
    const flushList = () => {
      if (list) { out += `</${list}>`; list = null; }
    };
    // 表格渲染
    const renderTbl = () => {
      if (!tbl.length) return "";
      let h = '<div class="table-scroll"><table><thead><tr>' + tbl[0].map((c) => `<th>${c}</th>`).join("") + "</tr></thead><tbody>";
      for (let i = 1; i < tbl.length; i++) {
        h += "<tr>" + tbl[i].map((c) => `<td>${c}</td>`).join("") + "</tr>";
      }
      h += "</tbody></table></div>";
      tbl = [];
      return h;
    };
    for (let i = 0; i < lines.length; i++) {
      const line = lines[i];
      const t = line.trim();
      const plc = t.match(/^\u0000(\d+)\u0000$/);
      if (plc) {
        flushPara(); flushList(); out += renderTbl(); out += blocks[+plc[1]] || "";
        continue;
      }
      if (!t) { flushPara(); flushList(); out += renderTbl(); continue; }
      // 表格：本行含 | 且下一行是分隔行
      if (t.includes("|") && i + 1 < lines.length && lines[i + 1].includes("-") && sepRe.test(lines[i + 1])) {
        flushPara(); flushList();
        if (!tbl.length) tbl.push(cells(line));
        i += 1; // 跳过分隔行
        while (i + 1 < lines.length && lines[i + 1].trim() && lines[i + 1].includes("|")) {
          i += 1;
          tbl.push(cells(lines[i]));
        }
        out += renderTbl();
        continue;
      }
      let m;
      if ((m = t.match(/^(#{1,6})\s+(.*)$/))) {
        flushPara(); flushList(); out += renderTbl();
        const n = m[1].length;
        out += `<h${n}>${inline(m[2])}</h${n}>`;
        continue;
      }
      if (/^(-{3,}|\*{3,}|_{3,})$/.test(t)) {
        flushPara(); flushList(); out += renderTbl(); out += "<hr>";
        continue;
      }
      if ((m = t.match(/^&gt;\s?(.*)$/))) {
        flushPara(); flushList(); out += renderTbl();
        let bq = [inline(m[1])];
        while (i + 1 < lines.length && /^\s*&gt;\s?/.test(lines[i + 1])) {
          i += 1;
          bq.push(inline(lines[i].trim().replace(/^&gt;\s?/, "")));
        }
        out += `<blockquote>${bq.join("<br>")}</blockquote>`;
        continue;
      }
      if ((m = t.match(/^[-*+]\s+(.*)$/))) {
        flushPara(); out += renderTbl();
        if (list !== "ul") { flushList(); out += "<ul>"; list = "ul"; }
        out += `<li>${inline(m[1])}</li>`;
        continue;
      }
      if ((m = t.match(/^\d+[.)]\s+(.*)$/))) {
        flushPara(); out += renderTbl();
        if (list !== "ol") { flushList(); out += "<ol>"; list = "ol"; }
        out += `<li>${inline(m[1])}</li>`;
        continue;
      }
      flushList(); out += renderTbl();
      para.push(inline(line));
    }
    flushPara(); flushList(); out += renderTbl();
    return out;
  }
  function chatAdd(kind, html) {
    const log = $("chat-log");
    const d = document.createElement("div");
    d.className = "chat-msg " + kind;
    d.innerHTML = html;
    log.appendChild(d);
    log.scrollTop = log.scrollHeight;
    return d;
  }
  function chatReset(on) {
    chatBusy = on;
    const inp = $("chat-input"), btn = $("chat-send");
    if (inp) inp.disabled = on;
    if (btn) btn.disabled = on;
  }
  // ---------- 「节点对话」：对话对象跟随顶部「节点」选择（单一节点切换组件）----------
  // 顶部选本机 → 对话在本进程跑（不给本机 open 设 MFA）；顶部选远程节点 → 经链路和该节点对话
  let chatTarget = "local";
  let chatMfaReq = false;

  function chatNodeEntry() {
    if (!CUR_NODE) return null;
    return nodeList.find((n) => !n.local && (n.chain || n.name) === CUR_NODE) || null;
  }
  function syncChatUi() {
    const entry = chatNodeEntry();
    const isLocal = chatTarget === "local";
    const noLink = !isLocal && entry && !entry.link;
    const label = isLocal
      ? "对话对象：本机（此机器 · 同进程，不用验证码）"
      : noLink
        ? `对话对象：${nodeDisplay(CUR_NODE)}（只读节点，无链路，不能对话）`
        : `对话对象：${nodeDisplay(CUR_NODE)}（经组网链路在对端跑）`;
    const el = $("chat-target");
    if (el) el.textContent = label;
    $("chat-totp-wrap").classList.toggle("hidden", !(!isLocal && !noLink && chatMfaReq));
    const start = $("chat-start");
    if (start) start.disabled = !!noLink;
  }
  async function loadChat() {
    if (!$("chat-target")) return;
    const entry = chatNodeEntry();
    chatTarget = !CUR_NODE ? "local" : entry ? entry.id || entry.name : "local";
    syncChatUi();
    fetch(chatPath("/api/node/chat/mfa"), { credentials: "same-origin" })
      .then((r) => r.json())
      .then((m) => {
        chatMfaReq = !!(m && m.required);
        syncChatUi();
      })
      .catch(() => {});
  }
  function chatCloseStream() {
    if (chatEs) {
      chatEs.close();
      chatEs = null;
    }
    const cid = chatCid;
    chatCid = null;
    document.body.classList.remove("chat-live");
    if (cid) chatPost("/api/node/chat/close", { cid }).catch(() => {});
  }
  async function chatStart() {
    const node = chatTarget;
    if (!node) return toast("没有可用的对话对象");
    chatCloseStream();
    $("chat-log").innerHTML = "";
    const totpEl = $("chat-totp");
    const body = { node };
    if (totpEl && totpEl.value.trim()) body.totp = totpEl.value.trim();
    let r;
    try {
      r = await chatPost("/api/node/chat/open", body);
    } catch (e) {
      chatAdd("err", String(e));
      throw e;
    }
    if (totpEl) totpEl.value = ""; // 一次性：开了就清掉（同一验证码不可重用）
    chatCid = r.cid;
    document.body.classList.add("chat-live");
    chatAdd("sys", `对话已打开：${esc(r.node || node)}`);
    const es = new EventSource(chatPath(`/api/node/chat/stream?cid=${encodeURIComponent(r.cid)}`));
    chatEs = es;
    es.onmessage = (m) => {
      let v;
      try { v = JSON.parse(m.data); } catch (e) { return; }
      if (v.ev === "opened") chatAdd("sys", `节点会话：<span class="mono">${esc(v.session || "")}</span>`);
      else if (v.ev === "say") chatAdd("bot", mdToHtml(v.text));
      else if (v.ev === "tool") chatAdd("tool", `🔧 ${esc(v.names || "")}`);
      else if (v.ev === "done") { chatAdd("bot", mdToHtml(v.text)); chatReset(false); }
      else if (v.ev === "error") { chatAdd("err", esc(v.msg || "出错")); chatReset(false); }
      else if (v.ev === "approval") {
        const box = chatAdd(
          "appr",
          `⚠️ 需要审批：<br>${mdToHtml(v.text || "")}<div class="appr-btns"><button data-d="allow_once">✅ 允许一次</button><button data-d="allow_always">⭐ 始终允许</button><button data-d="deny">❌ 拒绝</button></div>`
        );
        box.querySelectorAll("button").forEach((b) =>
          b.addEventListener("click", async () => {
            const d = b.dataset.d;
            box.querySelectorAll("button").forEach((x) => (x.disabled = true));
            try {
              await chatPost("/api/node/chat/approve", { cid: chatCid, decision: d });
              chatAdd("sys", `已答复：${d}`);
            } catch (e) {
              toast(String(e));
            }
          })
        );
      }
    };
    es.onerror = () => {
      if (chatEs === es) chatAdd("err", "事件流断开（可能节点断线）；重新点「开始对话」");
    };
  }
  async function chatSendText() {
    const inp = $("chat-input");
    const text = inp.value.trim();
    if (!text || !chatCid || chatBusy) return;
    chatAdd("me", mdToHtml(text));
    inp.value = "";
    chatReset(true);
    try {
      await chatPost("/api/node/chat/send", { cid: chatCid, text });
    } catch (e) {
      chatAdd("err", String(e));
      chatReset(false);
    }
  }
  $("chat-start").addEventListener("click", () => chatStart().catch((e) => toast(String(e))));
  $("chat-stop").addEventListener("click", () => { chatCloseStream(); chatAdd("sys", "已结束对话"); chatReset(false); });
  $("chat-send").addEventListener("click", () => chatSendText());
  $("chat-input").addEventListener("keydown", (e) => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); chatSendText(); } });
  $("btn-pause").addEventListener("click", async () => {
    try {
      const paused = $("btn-pause").dataset.paused === "1";
      if (paused) {
        await post("/api/resume", {});
        toast("▶️ 已恢复");
      } else {
        await post("/api/pause", { reason: "dashboard" });
        toast("⏸ 已暂停（新消息与定时任务不执行）");
      }
      loadStatus().catch(() => {});
    } catch (e) {
      toast(String(e));
    }
  });
  $("remote-back").addEventListener("click", () => {
    const sel = $("node-sel");
    if (sel) sel.value = "";
    applyNode("");
  });
  $("log-refresh").addEventListener("click", () => loadLogs().catch((e) => toast(String(e))));
  $("inc-refresh").addEventListener("click", () => loadIncidents().catch((e) => toast(String(e))));
  $("inc-days").addEventListener("change", () => loadIncidents().catch((e) => toast(String(e))));
  $("inc-export").addEventListener("click", () => exportIncidents().catch((e) => toast(String(e))));
  $("log-unit").addEventListener("change", () => loadLogs().catch((e) => toast(String(e))));
  $("log-lines").addEventListener("change", () => loadLogs().catch((e) => toast(String(e))));

  // ---------------- SSE ----------------
  let es = null;
  function startSSE() {
    let conn;
    try {
      conn = new EventSource(withProfile("/api/events"));
    } catch (e) {
      return;
    }
    es = conn;
    let lastId = -1;
    es.onopen = () => {
      const p = $("pill-live");
      p.textContent = "实时：已连接";
      p.className = "pill ok";
    };
    es.onerror = () => {
      const p = $("pill-live");
      p.textContent = "实时：重连中";
      p.className = "pill warn";
    };
    es.onmessage = (ev) => {
      let d;
      try {
        d = JSON.parse(ev.data);
      } catch (e) {
        return;
      }
      if (d.max_message_id === lastId) return;
      const prev = lastId;
      lastId = d.max_message_id;
      if (prev >= 0 && d.last) {
        toast(`新消息 [${d.last.session}] ${roleZh(d.last.role)}：${d.last.preview}`);
      }
      if (curTab === "sessions" && curSession && d.last && d.last.session === curSession) {
        openSession(curSession).catch(() => {});
      }
      if (curTab === "sessions" && !curSession) loadSessions().catch(() => {});
      if (curTab === "overview") loadStatus().catch(() => {});
    };
  }

  // 切配置档/节点后重连 SSE（快照跟着走；远端节点不做 SSE）
  function restartSSE() {
    if (es) {
      es.close();
      es = null;
    }
    if (CUR_NODE) {
      const p = $("pill-live");
      p.textContent = "实时：远程只读";
      p.className = "pill warn";
      return;
    }
    startSSE();
  }

  // 首屏（支持 #tab=sessions 之类深链；hash 带 nosse 时不连 SSE，截图/离线调试用）
  const hm = location.hash.match(/tab=([a-z]+)/);
  showTab(hm && loaders[hm[1]] ? hm[1] : "overview");
  loadStatus().catch(() => {}); // 填充 header 徽章（非概览标签也要有）
  if (!location.hash.includes("nosse")) startSSE();
  // 低频兜底刷新
  setInterval(() => {
    if (document.hidden) return;
    if (curTab === "logs") loadLogs().catch(() => {});
  }, 15000);
})();
