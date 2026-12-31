(function () {
  var inp = document.getElementById("mfa-code");
  var btn = document.getElementById("mfa-go");
  var msg = document.getElementById("mfa-msg");
  function setMsg(t) { if (msg) msg.textContent = t; }
  async function go() {
    var code = (inp.value || "").trim();
    if (!/^\d{6}$/.test(code)) { setMsg("请输入 6 位数字验证码"); inp.focus(); return; }
    btn.disabled = true;
    setMsg("验证中…");
    try {
      var r = await fetch("/api/login/mfa", {
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json", "X-Requested-With": "lyzbot-dashboard" },
        body: JSON.stringify({ code: code }),
      });
      var d = null;
      try { d = await r.json(); } catch (e) {}
      if (!r.ok) throw new Error((d && d.error) || String(r.status));
      setMsg("✅ 验证通过，正在进入…");
      location.href = "/";
    } catch (e) {
      setMsg("❌ " + (e && e.message ? e.message : e));
      inp.value = "";
      btn.disabled = false;
      inp.focus();
    }
  }
  if (btn) btn.addEventListener("click", go);
  if (inp) {
    inp.addEventListener("keydown", function (e) { if (e.key === "Enter") { e.preventDefault(); go(); } });
    inp.focus();
  }
})();
