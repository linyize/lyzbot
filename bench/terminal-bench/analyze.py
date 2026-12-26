#!/usr/bin/env python3
"""Terminal-Bench 2.0 结果失败归因分析。

用法:
  python3 analyze.py <job_dir> [--compare <baseline_job_dir>] [--json out.json] [--all]

对 job 目录里每个 trial 读 result.json / ctrf.json / agent/lyzbot.txt，
给出 reward、耗时、工具调用数、上下文压缩次数、证据打回、时间预算命中、
API 重试，并把失败归入 bucket：
  PASS         reward>=1
  TIMEOUT      AgentTimeoutError
  AGENT_ERR    其它 agent 侧异常（NonZeroAgentExitCode / RuntimeError…）
  VERIFIER_FAIL 奖励 0 且无异常（结果不对）
  INFRA        环境/网络/校验器超时（NetworkConnectionError / *SetupTimeout / VerifierTimeout / EnvironmentStart）
  PARTIAL      0<reward<1
"""
import argparse, json, glob, os, re, sys, collections

BUCKET = {
    "PASS": [], "TIMEOUT": [], "AGENT_ERR": [], "VERIFIER_FAIL": [], "INFRA": [], "PARTIAL": [],
}
INFRA_PREFIX = ("NetworkConnectionError", "VerifierTimeoutError",
                "EnvironmentStartTimeoutError", "AgentSetupTimeoutError")

RE_APPR = re.compile(r"smart approval 自动放行 terminal")
RE_COMP = re.compile(r"较早工具输出已压缩 (\d+) 条")
RE_EV = re.compile(r"证据校验未通过")
RE_BUDGET = re.compile(r"单轮运行超过时间预算")
RE_RETRY = re.compile(r"模型请求失败")
RE_STEPS = re.compile(r"并行执行 (\d+) 个工具调用")


def parse_trial(tdir):
    with open(os.path.join(tdir, "result.json")) as f:
        r = json.load(f)
    exc = r.get("exception_info") or {}
    exc_type = exc.get("exception_type")
    vr = r.get("verifier_result") or {}
    reward = (vr.get("rewards") or {}).get("reward")
    if reward is None:
        reward = 0.0 if exc_type else None

    # 日志信号
    log = os.path.join(tdir, "agent", "lyzbot.txt")
    signals = collections.Counter()
    if os.path.exists(log):
        s = open(log, errors="ignore").read()
        signals["term_calls"] = len(RE_APPR.findall(s))
        signals["compacts"] = len(RE_COMP.findall(s))
        signals["ev_rewrites"] = len(RE_EV.findall(s))
        signals["budget_hit"] = 1 if RE_BUDGET.search(s) else 0
        signals["api_retries"] = len(RE_RETRY.findall(s))
        signals["par_batches"] = sum(int(x) for x in RE_STEPS.findall(s))

    # 校验器失败测试名
    failed_tests = []
    fp = os.path.join(tdir, "verifier", "ctrf.json")
    if os.path.exists(fp):
        try:
            c = json.load(open(fp))
            for t in (c.get("results") or {}).get("tests", []):
                if t.get("status") == "failed":
                    failed_tests.append(t.get("name", "?").split("::")[-1])
        except Exception:
            pass

    # 耗时
    dur = None
    if r.get("started_at") and r.get("finished_at"):
        from datetime import datetime
        try:
            a = datetime.fromisoformat(r["started_at"].replace("Z", "+00:00"))
            b = datetime.fromisoformat(r["finished_at"].replace("Z", "+00:00"))
            dur = (b - a).total_seconds()
        except Exception:
            pass

    # bucket
    if exc_type and exc_type.startswith(INFRA_PREFIX):
        bucket = "INFRA"
    elif exc_type and "Timeout" in exc_type:
        bucket = "TIMEOUT"
    elif exc_type:
        bucket = "AGENT_ERR"
    elif reward is not None and reward >= 1:
        bucket = "PASS"
    elif reward is not None and reward > 0:
        bucket = "PARTIAL"
    else:
        bucket = "VERIFIER_FAIL"

    return {
        "task": r["task_name"],
        "trial": os.path.basename(tdir),
        "reward": reward if reward is not None else 0.0,
        "bucket": bucket,
        "exc": exc_type,
        "dur_s": dur,
        "term_calls": signals.get("term_calls", 0),
        "compacts": signals.get("compacts", 0),
        "ev_rewrites": signals.get("ev_rewrites", 0),
        "budget_hit": signals.get("budget_hit", 0),
        "api_retries": signals.get("api_retries", 0),
        "failed_tests": failed_tests[:6],
    }


def hint(t):
    """给失败行一个『下一步查哪』的提示（不武断下归因）。"""
    if t["bucket"] == "PASS":
        return ""
    if t["bucket"] == "INFRA":
        return "基础设施（网络/环境/校验器超时），非 harness/模型问题，可重跑"
    if t["bucket"] == "TIMEOUT":
        bits = []
        if t["budget_hit"]:
            bits.append("时间预算已注入收尾提示→模型未收尾")
        if t["compacts"] >= 5:
            bits.append(f"压缩 {t['compacts']} 次→上下文压力")
        if t["term_calls"] == 0:
            bits.append("0 次 terminal 调用→疑似卡在模型请求")
        if t["api_retries"] > 3:
            bits.append(f"API 重试 {t['api_retries']} 次→网络/模型端点慢")
        return "；".join(bits) or "超时但无明确信号，看 lyzbot.txt 尾部"
    if t["bucket"] == "AGENT_ERR":
        return f"agent 异常 {t['exc']}；看 exception.txt 栈尾"
    if t["bucket"] == "VERIFIER_FAIL":
        bits = []
        if t["failed_tests"]:
            bits.append("失败测试: " + ", ".join(t["failed_tests"]))
        if t["ev_rewrites"]:
            bits.append(f"证据校验打回 {t['ev_rewrites']} 次")
        if t["compacts"] >= 5:
            bits.append(f"压缩 {t['compacts']} 次")
        return "；".join(bits) or "看 verifier/test-stdout.txt"
    return ""


def load(job):
    trials = [parse_trial(d) for d in sorted(glob.glob(os.path.join(job, "*__*")))
              if os.path.exists(os.path.join(d, "result.json"))]
    return trials


def print_job(job, trials, show_all=False):
    n = len(trials)
    mean = sum(t["reward"] for t in trials) / n if n else 0
    bc = collections.Counter(t["bucket"] for t in trials)
    print(f"\n== {os.path.basename(job.rstrip('/'))}  n={n}  mean={mean:.3f}  "
          + "  ".join(f"{k}={v}" for k, v in sorted(bc.items())))
    rows = trials if show_all else [t for t in trials if t["bucket"] != "PASS"]
    if not rows:
        print("  (无失败)")
        return
    w = 30
    for t in sorted(rows, key=lambda x: (x["bucket"], x["task"])):
        d = f"{t['dur_s']:.0f}s" if t["dur_s"] else "?"
        print(f"  {t['bucket']:13s} {t['task'][:w]:{w}s} rew={t['reward']:.1f} dur={d:>6s} "
              f"term={t['term_calls']:<3d} cmp={t['compacts']:<2d} ev={t['ev_rewrites']} "
              f"bud={t['budget_hit']} retry={t['api_retries']}")
        h = hint(t)
        if h:
            print(f"                └─ {h}")


def compare(bname, cur_name, base, cur):
    bt = {t["task"]: t for t in base}
    ct = {t["task"]: t for t in cur}
    common = [k for k in ct if k in bt]
    if not common:
        return
    bm = sum(bt[k]["reward"] for k in common) / len(common)
    cm = sum(ct[k]["reward"] for k in common) / len(common)
    print(f"\n== 对比 {bname} → {cur_name}（共同 {len(common)} 题）: "
          f"mean {bm:.3f} → {cm:.3f} ({cm - bm:+.3f})")
    gains = [k for k in common if ct[k]["reward"] > bt[k]["reward"]]
    losses = [k for k in common if ct[k]["reward"] < bt[k]["reward"]]
    if gains:
        print("  ↑ 变好:", ", ".join(gains))
    if losses:
        print("  ↓ 变差:", ", ".join(losses))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("job")
    ap.add_argument("--compare", default=None)
    ap.add_argument("--json", default=None)
    ap.add_argument("--all", action="store_true", help="含 PASS 行")
    a = ap.parse_args()
    cur = load(a.job)
    print_job(a.job, cur, a.all)
    if a.compare:
        compare(os.path.basename(a.compare.rstrip("/")),
                os.path.basename(a.job.rstrip("/")), load(a.compare), cur)
    if a.json:
        json.dump(cur, open(a.json, "w"), ensure_ascii=False, indent=1)
        print("wrote", a.json)


if __name__ == "__main__":
    main()
