/* lyzbot dashboard P0 —— 只读控制台（vanilla JS，无外部依赖） */
(function () {
  "use strict";

  const $ = (id) => document.getElementById(id);
  const esc = (s) =>
    String(s == null ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");

  async function api(path) {
    const r = await fetch(path, { credentials: "same-origin" });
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

  // ---------------- 概览 ----------------
  async function loadStatus() {
    const d = await api("/api/status");
    $("pill-model").textContent = "model: " + (d.model || "?");
    const ch = (d.channels || []).join(" ") || "无";
    const p = $("pill-chan");
    p.textContent = "通道: " + ch;
    p.className = "pill " + (ch === "无" ? "warn" : "ok");
    const pp = $("pill-pause");
    pp.textContent = d.paused ? "⏸ 已暂停" : "▶️ 运行中";
    pp.className = "pill " + (d.paused ? "warn" : "ok");

    const cards = [
      ["会话", d.sessions],
      ["消息", d.messages],
      ["cron", `${d.cron_enabled ?? "?"}/${d.cron ?? "?"} 启用`],
      ["工具", d.tools],
      ["技能", d.skills],
      ["DB", (d.db_size_mb != null ? d.db_size_mb.toFixed(2) : "?") + " MB"],
      ["profile", d.profile || "default"],
      ["api_base", (d.api_base || "").replace(/^https?:\/\//, "")],
    ];
    let html = cards
      .map(([k, v]) => `<div class="card"><div class="k">${esc(k)}</div><div class="v">${esc(v)}</div></div>`)
      .join("");
    const svc = (d.services || [])
      .map(
        (s) =>
          `<div class="card"><div class="k">服务 ${esc(s.unit)}</div><div class="v small">${
            s.running ? "✅ running" : "⚠️ 未运行"
          } <span class="dim">${esc(s.state || "")}</span></div></div>`
      )
      .join("");
    if (d.db_error) html += `<div class="card"><div class="k">db</div><div class="v small">${esc(d.db_error)}</div></div>`;
    if (d.config_error) html += `<div class="card"><div class="k">config</div><div class="v small">${esc(d.config_error)}</div></div>`;
    $("overview").innerHTML = html + svc;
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
      `<h2>技能 (${(sk.skills || []).length})</h2><table><tr><th>名称</th><th>描述</th></tr>${skHtml}</table>` +
      `<h2>工具 (${(tl.tools || []).length})</h2><table><tr><th>名称</th><th>描述</th></tr>${tlHtml}</table>`;
  }

  // ---------------- 会话 ----------------
  let curSession = null;

  async function loadSessions() {
    const d = await api("/api/sessions");
    const rows = (d.sessions || [])
      .map(
        (s) =>
          `<tr class="clickable" data-session="${esc(s.session)}"><td class="mono">${esc(s.session)}</td><td>${esc(
            s.messages
          )}</td><td>${fmtTime(s.last_ts)}</td><td class="dim">${esc(s.preview)}</td></tr>`
      )
      .join("");
    $("sess-list").innerHTML = `<table><tr><th>session</th><th>条数</th><th>最后活动</th><th>最后消息</th></tr>${rows}</table>`;
    document.querySelectorAll("#sess-list tr.clickable").forEach((tr) => {
      tr.addEventListener("click", () => openSession(tr.dataset.session));
    });
  }

  async function openSession(key) {
    curSession = key;
    const d = await api(`/api/sessions/${encodeURIComponent(key)}/messages?limit=200`);
    const msgs = (d.messages || [])
      .map(
        (m) =>
          `<div class="msg role-${esc(m.role)}"><div class="meta">${esc(m.role)} · ${fmtTime(m.ts)} · #${esc(
            m.id
          )}</div><div class="content">${esc(m.content)}</div></div>`
      )
      .join("");
    const sum = d.summary ? `<h2>摘要</h2><div class="mem-item">${esc(d.summary)}</div>` : "";
    $("sess-view").innerHTML =
      `<div class="head"><span class="key">${esc(key)}</span><span class="dim">${(d.messages || []).length} 条（最近 200）</span>` +
      `<button id="sess-back">← 返回列表</button></div>${sum}${msgs || '<div class="dim">（无消息）</div>'}`;
    $("sess-list").classList.add("hidden");
    $("sess-view").classList.remove("hidden");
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
    $("usage-days").innerHTML = `<h2>近 30 天（prompt + completion）</h2>${bars || '<div class="dim">（无用量记录）</div>'}`;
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
    $("usage-sess").innerHTML = `<h2>按会话 Top 20</h2><table><tr><th>session</th><th>prompt</th><th>completion</th><th>合计</th></tr>${rows}</table>`;
  }

  // ---------------- Cron ----------------
  async function loadCron() {
    const d = await api("/api/cron");
    const rows = (d.cron || [])
      .map(
        (c) =>
          `<tr><td>${esc(c.id)}</td><td class="mono">${esc(c.cron)}</td><td>${c.enabled ? "✅" : "⛔"}</td><td class="mono">${esc(
            c.target
          )}</td><td>${fmtTime(c.last_run)}</td><td>${esc(c.script)}</td><td class="dim">${esc(c.prompt)}</td></tr>`
      )
      .join("");
    $("cron-list").innerHTML = `<table><tr><th>id</th><th>cron</th><th>启用</th><th>target</th><th>上次触发</th><th>script</th><th>prompt</th></tr>${
      rows || '<tr><td colspan="7" class="dim">（无定时任务）</td></tr>'
    }</table>`;
  }

  // ---------------- 记忆 ----------------
  async function loadMemory() {
    const d = await api("/api/memory");
    const mems = d.memories || [];
    const group = (store) =>
      mems
        .filter((m) => m.store === store)
        .map((m) => `<div class="mem-item">${esc(m.content)}</div>`)
        .join("") || '<div class="dim">（空）</div>';
    $("mem-list").innerHTML =
      `<h2>memory（助手笔记）</h2>${group("memory")}<h2>user（用户画像）</h2>${group("user")}`;
  }

  // ---------------- 日志 ----------------
  async function loadLogs() {
    const unit = $("log-unit").value;
    const lines = $("log-lines").value;
    const txt = await api(`/api/logs?unit=${encodeURIComponent(unit)}&lines=${encodeURIComponent(lines)}`);
    $("log-out").textContent = typeof txt === "string" ? txt : JSON.stringify(txt, null, 2);
  }

  // ---------------- tabs ----------------
  const loaders = {
    overview: () => Promise.all([loadStatus(), loadSkillsTools()]),
    sessions: loadSessions,
    usage: loadUsage,
    cron: loadCron,
    memory: loadMemory,
    logs: loadLogs,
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
  $("log-refresh").addEventListener("click", () => loadLogs().catch((e) => toast(String(e))));
  $("log-unit").addEventListener("change", () => loadLogs().catch((e) => toast(String(e))));
  $("log-lines").addEventListener("change", () => loadLogs().catch((e) => toast(String(e))));

  // ---------------- SSE ----------------
  function startSSE() {
    let es;
    try {
      es = new EventSource("/api/events");
    } catch (e) {
      return;
    }
    let lastId = -1;
    es.onopen = () => {
      const p = $("pill-live");
      p.textContent = "live: ✅";
      p.className = "pill ok";
    };
    es.onerror = () => {
      const p = $("pill-live");
      p.textContent = "live: 重连中";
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
        toast(`新消息 [${d.last.session}] ${d.last.role}: ${d.last.preview}`);
      }
      if (curTab === "sessions" && curSession && d.last && d.last.session === curSession) {
        openSession(curSession).catch(() => {});
      }
      if (curTab === "sessions" && !curSession) loadSessions().catch(() => {});
      if (curTab === "overview") loadStatus().catch(() => {});
    };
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
