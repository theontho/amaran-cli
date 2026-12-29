# `amaran-cli` Agent Eval Harness

Reproducible evaluation suite built from real recurring agent failure patterns in `amaran-cli` (TypeScript/Rust dual-stack idioms, consolidated Rust integration tests, Biome/ESLint/Rust verification gates, non-sleeping BLE tests, silent-fixture BLE proxy invariants, privacy-by-default location redaction, CLI subcommands/config isolation, and classic-script dashboard sync).

## Quick Start

```bash
# Run all cases with the default Gemini model (gemini-4-carbon-medium) and 3 workers
python3 evals/agent-eval/run_eval.py --tag baseline

# Run a single case while iterating
python3 evals/agent-eval/run_eval.py --tag debug --case ts-rust-idiom-parity --keep-tmp

# Compare two saved runs
python3 evals/agent-eval/run_eval.py --compare evals/agent-eval/results/baseline.json evals/agent-eval/results/final.json
```

## Layout

- `config.json` — paths to repo `AGENTS.md`, skills directories (`.agents/skills`), rule directories (`.agent/rules`), default `agy` model, concurrency (`workers`), timeout, and optional `system_overlay.md`.
- `cases.json` — self-contained failure cases (`id`, `title`, `history_pattern`, `prompt`, `fixture_files`, `checks`).
- `run_eval.py` — stdlib-only Python 3.10+ runner that constructs an isolated temp git sandbox per case, runs `agy -p ... --output-format json` in parallel, grades outputs + workspace files + command checks + `agy` transcript tool calls, prints a scoreboard, and writes sanitized results to `evals/agent-eval/results/<tag>.json`.

## Iterating

1. Capture an unmodified baseline: `python3 evals/agent-eval/run_eval.py --tag baseline`
2. Improve generalizable guidance in `AGENTS.md`, reusable procedures in `.agents/skills/`, or repo helper tooling.
3. Re-run with `--tag iter1` (and `--tag final`), then compare against `baseline.json`.
4. Never hardcode eval answers into `AGENTS.md` or skills; every rule must be genuinely useful engineering guidance.
