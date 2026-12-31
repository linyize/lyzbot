# Polyglot benchmark (Aider)

Run date: **2027-01-01** · lyzbot **0.6.3** · model **deepseek-flash** (`https://api.deepseek.com/v1`) · Linux x86_64 (dev box) · single run, 4 parallel workers

## Result

| pass@1 (no retry) | pass@2 (one error-feedback retry) | wall time | mean chat / exercise |
| ---: | ---: | ---: | ---: |
| 218 / 225 — **96.9 %** | 225 / 225 — **100.0 %** | 1630 s | 27.1 s |

Per language (pass@2): cpp 26/26 · go 39/39 · java 47/47 · javascript 49/49 · python 34/34 · rust 30/30.
The 7 exercises that needed the second attempt: `python/grep`, `go/counter`,
`javascript/{affine-cipher,bowling,complex-numbers,rational-numbers,resistor-color-trio}`.
Full per-exercise data: [`data/polyglot-2027-01-01.jsonl`](data/polyglot-2027-01-01.jsonl).

Raw logs (5.2 MB): https://github.com/linyize/lyzbot/releases/download/eval-polyglot-2027-01-01/polyglot-2027-01-01-logs.tar.gz
— per exercise the isolated lyzbot home (`lyzbot.db` with prompt/final answer/tool calls,
`audit.jsonl`), the final source files with build artifacts stripped, `results.jsonl` with the
full test-command output of every attempt, and the runner (`harness/run_lyzbot.py`,
`harness/Dockerfile`).

## What was run

Corpus: [Aider-AI/polyglot-benchmark](https://github.com/Aider-AI/polyglot-benchmark) — 225 Exercism
practice exercises (the same corpus and revision used by aider's leaderboard).

Protocol follows aider's `benchmark/benchmark.py`:

- prompt = `.docs/introduction.md` + `.docs/instructions.md` + `instructions.append.md` + the
  "modify the supplied files: …" addendum
- each exercise is copied fresh, one isolated `LYZBOT_HOME` per exercise
- agent runs as `lyzbot chat "<prompt>"` (lyzbot's own tools: terminal, file edit, …) with a
  900 s budget per exercise; after the run the language's test command is executed
  (`pytest`, `cargo test -- --include-ignored`, `go test ./...`, `npm test`, cmake+make,
  `./gradlew test`)
- on test failure the test output is appended to the prompt and a second attempt is made
- everything (agent + LLM-written code + tests) runs inside a docker image
  (`polyglot:eval`: all six toolchains + the lyzbot binary), never on the host

## Caveats — read before comparing numbers

- **This is an agentic run, not an aider single-edit run.** lyzbot can run the tests itself
  during its turn and iterate until green, so pass@1 here is not comparable to leaderboard rows
  produced by aider's external edit loop with the same "2 tries" contract.
- **Model**: `deepseek-flash` served by DeepSeek's API; the run cost was not metered.
- **Test files were not modified** by the agent; for JavaScript the harness applies aider's
  `sed xtest → test` (same as aider's `npm-test.sh`). Verified: no test/spec file differs from
  the corpus except that `xtest` rename.
