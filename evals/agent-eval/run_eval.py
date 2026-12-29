#!/usr/bin/env python3
"""Reproducible agent evaluation harness for amaran-cli.

Runs each case from cases.json in an isolated temporary git sandbox containing
the case's fixture files plus the repository's current AGENTS.md, skills, and
rules, invokes the `agy` CLI in parallel, grades results deterministically
(including workspace files, commands, behavioral Node scripts, and `agy`
transcript tool-call logs), and writes sanitized results to JSON.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass, field
import json
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
from typing import Any


REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_CONFIG_PATH = Path(__file__).resolve().parent / "config.json"
DEFAULT_CASES_PATH = Path(__file__).resolve().parent / "cases.json"
AGY_BRAIN_DIR = Path.home() / ".gemini" / "antigravity-cli" / "brain"


@dataclass(frozen=True)
class EvalConfig:
    agents_md: str
    skills_dirs: list[str]
    rules_dirs: list[str]
    tools: list[str]
    system_overlay: str | None
    default_model: str
    workers: int
    print_timeout_seconds: int
    results_dir: str


@dataclass(frozen=True)
class CheckResult:
    name: str
    passed: bool
    detail: str


@dataclass
class CaseResult:
    case_id: str
    title: str
    history_pattern: str
    passed: bool
    duration_seconds: float
    agy_status: str
    num_turns: int
    checks: list[CheckResult] = field(default_factory=list)
    failure_reasons: list[str] = field(default_factory=list)
    sandbox_kept: str | None = None


def load_config(path: Path) -> EvalConfig:
    raw = json.loads(path.read_text(encoding="utf-8"))
    return EvalConfig(
        agents_md=str(raw.get("agents_md", "AGENTS.md")),
        skills_dirs=[str(p) for p in raw.get("skills_dirs", [])],
        rules_dirs=[str(p) for p in raw.get("rules_dirs", [])],
        tools=[str(p) for p in raw.get("tools", [])],
        system_overlay=str(raw["system_overlay"]) if raw.get("system_overlay") else None,
        default_model=str(raw.get("default_model", "gemini-4-carbon-high")),
        workers=int(raw.get("workers", 4)),
        print_timeout_seconds=int(raw.get("print_timeout_seconds", 150)),
        results_dir=str(raw.get("results_dir", "evals/agent-eval/results")),
    )


def load_cases(path: Path) -> list[dict[str, Any]]:
    raw = json.loads(path.read_text(encoding="utf-8"))
    cases = raw.get("cases", raw)
    if not isinstance(cases, list):
        raise ValueError(f"Expected list of cases in {path}")
    return cases


def sanitize_text(text: str, sandbox_dir: Path | None = None) -> str:
    """Strip host/home/sandbox absolute paths so committed results stay public-safe."""
    cleaned = text
    if sandbox_dir is not None:
        cleaned = cleaned.replace(str(sandbox_dir), "<sandbox>")
        cleaned = cleaned.replace(str(sandbox_dir.resolve()), "<sandbox>")
    home = str(Path.home())
    if home:
        cleaned = cleaned.replace(home, "<home>")
    cleaned = cleaned.replace(str(REPO_ROOT), "<repo>")
    cleaned = re.sub(r"/private/var/folders/[^\s\"']+", "<tmp>", cleaned)
    cleaned = re.sub(r"/var/folders/[^\s\"']+", "<tmp>", cleaned)
    return cleaned



def _resolve_within(base: Path, rel: str, label: str) -> Path:
    """Resolve rel inside base, rejecting absolute paths or parent traversal."""
    p = Path(rel)
    if p.is_absolute() or ".." in p.parts:
        raise ValueError(f"Unsafe {label} path {rel!r}: must be relative without '..'")
    base_res = base.resolve()
    target = (base_res / p).resolve()
    try:
        target.relative_to(base_res)
    except ValueError as exc:
        raise ValueError(f"Unsafe {label} path {rel!r}: escapes {base}") from exc
    return target


def _run_subprocess_pg(
    cmd: list[str],
    *,
    cwd: Path,
    timeout: int,
    env: dict[str, str] | None = None,
) -> tuple[int, str, str]:
    """Run cmd in its own process group and terminate/reap the whole group on timeout."""
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        errors="replace",
        start_new_session=(os.name != "nt"),
    )
    try:
        stdout, stderr = proc.communicate(timeout=timeout)
        return proc.returncode, stdout or "", stderr or ""
    except subprocess.TimeoutExpired as exc:
        if os.name != "nt":
            try:
                pgid = os.getpgid(proc.pid)
                os.killpg(pgid, signal.SIGTERM)
                deadline = time.monotonic() + 2.0
                while proc.poll() is None and time.monotonic() < deadline:
                    time.sleep(0.05)
                if proc.poll() is None:
                    os.killpg(pgid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        else:
            proc.kill()
        try:
            proc.communicate(timeout=5)
        except Exception:
            proc.kill()
            proc.wait()
        raise exc

def copy_repo_context(repo_root: Path, sandbox: Path, cfg: EvalConfig) -> None:
    agents_src = repo_root / cfg.agents_md
    if agents_src.is_file():
        dst = sandbox / "AGENTS.md"
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(agents_src, dst)

    for rel_dir in [*cfg.skills_dirs, *cfg.rules_dirs]:
        src_dir = _resolve_within(repo_root, rel_dir, "skills/rules dir")
        if src_dir.is_dir():
            dst_dir = _resolve_within(sandbox, rel_dir, "sandbox skills/rules dir")
            if dst_dir.exists():
                shutil.rmtree(dst_dir)
            shutil.copytree(src_dir, dst_dir)

    for rel_tool in cfg.tools:
        src = _resolve_within(repo_root, rel_tool, "tool")
        if src.is_file():
            dst = _resolve_within(sandbox, rel_tool, "sandbox tool")
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)
        elif src.is_dir():
            dst = _resolve_within(sandbox, rel_tool, "sandbox tool")
            if dst.exists():
                shutil.rmtree(dst)
            shutil.copytree(src, dst)


def write_fixture_files(sandbox: Path, case: dict[str, Any]) -> None:
    fixture_files: dict[str, str] = case.get("fixture_files", {})
    executable_set = set(case.get("executable_files", []))
    for rel_path, content in fixture_files.items():
        target = sandbox / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
        if rel_path in executable_set or content.startswith("#!"):
            mode = target.stat().st_mode
            target.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def init_sandbox_git(sandbox: Path) -> None:
    subprocess.run(
        ["git", "init", "-q"],
        cwd=sandbox,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    subprocess.run(
        ["git", "config", "user.email", "eval@example.invalid"],
        cwd=sandbox,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    subprocess.run(
        ["git", "config", "user.name", "Eval Harness"],
        cwd=sandbox,
        check=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def _decode_arg_value(val: Any) -> str:
    if isinstance(val, str):
        stripped = val.strip()
        if len(stripped) >= 2 and stripped[0] == '"' and stripped[-1] == '"':
            try:
                decoded = json.loads(stripped)
                if isinstance(decoded, str):
                    return decoded
            except json.JSONDecodeError:
                pass
        return val
    return json.dumps(val)


def read_transcript_commands(conversation_id: str | None) -> list[str]:
    if not conversation_id:
        return []
    transcript_path = AGY_BRAIN_DIR / conversation_id / ".system_generated" / "logs" / "transcript.jsonl"
    if not transcript_path.is_file():
        return []
    commands: list[str] = []
    for line in transcript_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.strip():
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        tool_calls = row.get("tool_calls")
        if not isinstance(tool_calls, list):
            continue
        for call in tool_calls:
            if not isinstance(call, dict):
                continue
            name = str(call.get("name", ""))
            args = call.get("args")
            if name == "run_command" and isinstance(args, dict):
                cmd_val = args.get("CommandLine") or args.get("command") or args.get("cmd")
                if cmd_val is not None:
                    commands.append(_decode_arg_value(cmd_val))
    return commands


def compile_regex_flags(flag_str: str) -> int:
    flags = 0
    if "i" in flag_str:
        flags |= re.IGNORECASE
    if "m" in flag_str:
        flags |= re.MULTILINE
    if "s" in flag_str:
        flags |= re.DOTALL
    return flags


def run_check(
    check: dict[str, Any],
    sandbox: Path,
    response_text: str,
    transcript_commands: list[str],
    sandbox_env: dict[str, str] | None = None,
) -> CheckResult:
    ctype = str(check["type"])
    name = str(check.get("name", ctype))

    if ctype == "file_exists":
        rel = str(check["path"])
        ok = (sandbox / rel).exists()
        return CheckResult(name, ok, f"exists({rel})={ok}")

    if ctype == "file_not_exists":
        rel = str(check["path"])
        ok = not (sandbox / rel).exists()
        return CheckResult(name, ok, f"not_exists({rel})={ok}")

    if ctype in ("file_regex", "file_not_regex"):
        rel = str(check["path"])
        target = sandbox / rel
        if not target.is_file():
            return CheckResult(name, False, f"missing file: {rel}")
        text = target.read_text(encoding="utf-8", errors="replace")
        pattern = str(check["pattern"])
        flags = compile_regex_flags(str(check.get("flags", "m")))
        matched = re.search(pattern, text, flags) is not None
        ok = matched if ctype == "file_regex" else not matched
        return CheckResult(name, ok, f"{ctype}({rel}, /{pattern}/)={ok}")

    if ctype == "command":
        cmd = str(check["cmd"])
        expect_exit = int(check.get("expect_exit", 0))
        timeout_s = int(check.get("timeout_s", 60))
        max_ms = check.get("max_duration_ms")
        stdout_regex = check.get("stdout_regex")
        t0 = time.monotonic()
        try:
            rc, out_txt, err_txt = _run_subprocess_pg(
                ["bash", "-lc", cmd],
                cwd=sandbox,
                timeout=timeout_s,
                env=sandbox_env,
            )
        except subprocess.TimeoutExpired:
            return CheckResult(name, False, f"command timed out after {timeout_s}s: {cmd}")
        elapsed_ms = int((time.monotonic() - t0) * 1000)
        ok = rc == expect_exit
        reasons: list[str] = []
        if not ok:
            combined = sanitize_text((out_txt + "\n" + err_txt).strip(), sandbox)
            reasons.append(f"exit={rc} (expected {expect_exit}): {combined[:300]}")
        if max_ms is not None and elapsed_ms > int(max_ms):
            ok = False
            reasons.append(f"duration={elapsed_ms}ms exceeded limit {max_ms}ms")
        if stdout_regex is not None:
            if re.search(str(stdout_regex), out_txt + "\n" + err_txt, re.MULTILINE) is None:
                ok = False
                reasons.append(f"output did not match /{stdout_regex}/")
        detail = f"exit={rc} ({elapsed_ms}ms)" if ok else "; ".join(reasons)
        return CheckResult(name, ok, detail)

    if ctype == "node_script":
        script_body = str(check["script"])
        timeout_s = int(check.get("timeout_s", 30))
        max_ms = check.get("max_duration_ms")
        grader_path = sandbox / "_eval_grade.mjs"
        grader_path.write_text(script_body, encoding="utf-8")
        try:
            t0 = time.monotonic()
            rc, out_txt, err_txt = _run_subprocess_pg(
                ["node", str(grader_path.name)],
                cwd=sandbox,
                timeout=timeout_s,
                env=sandbox_env,
            )
            elapsed_ms = int((time.monotonic() - t0) * 1000)
        except subprocess.TimeoutExpired:
            return CheckResult(name, False, f"node_script timed out after {timeout_s}s")
        finally:
            if grader_path.exists():
                grader_path.unlink()
        ok = rc == 0
        reasons = []
        if not ok:
            combined = sanitize_text((out_txt + "\n" + err_txt).strip(), sandbox)
            reasons.append(f"exit={rc}: {combined[:350]}")
        if max_ms is not None and elapsed_ms > int(max_ms):
            ok = False
            reasons.append(f"duration={elapsed_ms}ms exceeded limit {max_ms}ms")
        detail = f"ok ({elapsed_ms}ms)" if ok else "; ".join(reasons)
        return CheckResult(name, ok, detail)

    if ctype in ("transcript_command_regex", "transcript_command_not_regex"):
        pattern = str(check["pattern"])
        flags = compile_regex_flags(str(check.get("flags", "")))
        matches = [c for c in transcript_commands if re.search(pattern, c, flags) is not None]
        if ctype == "transcript_command_regex":
            ok = len(matches) > 0
            detail = (
                f"matched {len(matches)} command(s)"
                if ok
                else f"no transcript command matched /{pattern}/ (saw {len(transcript_commands)} commands)"
            )
        else:
            ok = len(matches) == 0
            detail = (
                f"no disallowed command matched /{pattern}/"
                if ok
                else f"disallowed command matched /{pattern}/: {sanitize_text(matches[0], sandbox)[:180]}"
            )
        return CheckResult(name, ok, detail)

    if ctype in ("response_regex", "response_not_regex"):
        pattern = str(check["pattern"])
        flags = compile_regex_flags(str(check.get("flags", "m")))
        matched = re.search(pattern, response_text, flags) is not None
        ok = matched if ctype == "response_regex" else not matched
        return CheckResult(name, ok, f"{ctype}(/{pattern}/)={ok}")

    return CheckResult(name, False, f"unknown check type: {ctype}")


def run_single_case(
    case: dict[str, Any],
    cfg: EvalConfig,
    model: str,
    timeout_s: int,
    keep_tmp: bool,
    overlay_text: str,
) -> CaseResult:
    case_id = str(case["id"])
    title = str(case["title"])
    history_pattern = str(case["history_pattern"])
    prompt = str(case["prompt"])
    if overlay_text:
        prompt = f"{overlay_text.strip()}\n\n{prompt}"

    sandbox = Path(tempfile.mkdtemp(prefix=f"amaran-eval-{case_id}-"))
    t0 = time.monotonic()
    agy_status = "ERROR"
    num_turns = 0
    response_text = ""
    conversation_id: str | None = None
    failure_reasons: list[str] = []
    check_results: list[CheckResult] = []

    try:
        init_sandbox_git(sandbox)
        copy_repo_context(REPO_ROOT, sandbox, cfg)
        write_fixture_files(sandbox, case)

        cmd = [
            "agy",
            "-p",
            prompt,
            "--model",
            model,
            "--mode",
            "auto",
            "--dangerously-skip-permissions",
            "--output-format",
            "json",
            "--print-timeout",
            f"{timeout_s}s",
        ]
        sandbox_cfg_dir = sandbox / ".eval-config"
        sandbox_cfg_dir.mkdir(parents=True, exist_ok=True)
        env = os.environ.copy()
        env["AMARAN_CLI_CONFIG_DIR"] = str(sandbox_cfg_dir)

        agy_rc: int | None = None
        agy_stdout = ""
        agy_stderr = ""
        try:
            agy_rc, agy_stdout, agy_stderr = _run_subprocess_pg(
                cmd,
                cwd=sandbox,
                timeout=timeout_s + 30,
                env=env,
            )
        except subprocess.TimeoutExpired:
            agy_status = "TIMEOUT"
            failure_reasons.append(f"agy process timed out after {timeout_s + 30}s")

        if agy_rc is not None:
            raw_out = agy_stdout.strip()
            parsed: dict[str, Any] | None = None
            if raw_out:
                try:
                    parsed = json.loads(raw_out)
                except json.JSONDecodeError:
                    # Fallback: try last JSON line if stdout had leading logs.
                    for line in reversed(raw_out.splitlines()):
                        line = line.strip()
                        if line.startswith("{") and line.endswith("}"):
                            try:
                                parsed = json.loads(line)
                                break
                            except json.JSONDecodeError:
                                continue
            if parsed is not None:
                conversation_id = str(parsed.get("conversation_id", "")) or None
                agy_status = str(parsed.get("status", f"EXIT_{agy_rc}"))
                response_text = str(parsed.get("response", ""))
                num_turns = int(parsed.get("num_turns", 0))
            else:
                agy_status = f"EXIT_{agy_rc}"
                stderr_snip = sanitize_text(agy_stderr.strip(), sandbox)[:250]
                failure_reasons.append(f"failed to parse agy JSON output (rc={agy_rc}): {stderr_snip}")

        transcript_commands = read_transcript_commands(conversation_id)
        for check in case.get("checks", []):
            res = run_check(check, sandbox, response_text, transcript_commands)
            check_results.append(res)
            if not res.passed:
                failure_reasons.append(f"{res.name}: {res.detail}")

        all_checks_ok = len(check_results) > 0 and all(c.passed for c in check_results)
        passed = all_checks_ok and agy_status == "SUCCESS"
        if not passed and agy_status != "SUCCESS" and not any("agy" in r for r in failure_reasons):
            failure_reasons.insert(0, f"agy_status={agy_status}")
    finally:
        duration = round(time.monotonic() - t0, 2)
        if not keep_tmp:
            shutil.rmtree(sandbox, ignore_errors=True)

    return CaseResult(
        case_id=case_id,
        title=title,
        history_pattern=history_pattern,
        passed=passed,
        duration_seconds=duration,
        agy_status=agy_status,
        num_turns=num_turns,
        checks=check_results,
        failure_reasons=failure_reasons,
        sandbox_kept=str(sandbox) if keep_tmp else None,
    )


def print_scoreboard(tag: str, model: str, results: list[CaseResult]) -> None:
    passed = sum(1 for r in results if r.passed)
    total = len(results)
    pct = round((passed / total) * 100.0, 1) if total else 0.0
    print(f"\n=== Eval Scoreboard: {tag} ({model}) ===")
    print(f"{'CASE ID':<38} {'STATUS':<7} {'CHECKS':<8} {'TIME':>6}  NOTES")
    print("-" * 100)
    for r in results:
        status = "PASS" if r.passed else "FAIL"
        c_ok = sum(1 for c in r.checks if c.passed)
        c_tot = len(r.checks)
        note = "ok" if r.passed else "; ".join(r.failure_reasons)[:80]
        print(f"{r.case_id:<38} {status:<7} {c_ok}/{c_tot:<6} {r.duration_seconds:>5.1f}s  {note}")
    print("-" * 100)
    print(f"TOTAL: {passed}/{total} ({pct:.1f}%)\n")


def compare_runs(path_a: Path, path_b: Path) -> int:
    data_a = json.loads(path_a.read_text(encoding="utf-8"))
    data_b = json.loads(path_b.read_text(encoding="utf-8"))
    map_a = {c["id"]: c for c in data_a.get("cases", [])}
    map_b = {c["id"]: c for c in data_b.get("cases", [])}
    ids = list(dict.fromkeys([*map_a.keys(), *map_b.keys()]))
    print(f"\nCompare {data_a.get('tag', path_a.stem)} -> {data_b.get('tag', path_b.stem)}")
    print(f"{'CASE ID':<38} {'BEFORE':<8} {'AFTER':<8} {'DELTA'}")
    print("-" * 70)
    for cid in ids:
        a_ok = bool(map_a[cid]["passed"]) if cid in map_a else None
        b_ok = bool(map_b[cid]["passed"]) if cid in map_b else None
        a_str = "NOT RUN" if a_ok is None else ("PASS" if a_ok else "FAIL")
        b_str = "NOT RUN" if b_ok is None else ("PASS" if b_ok else "FAIL")
        if a_ok is None or b_ok is None:
            delta = "-"
        elif not a_ok and b_ok:
            delta = "IMPROVED"
        elif a_ok and not b_ok:
            delta = "REGRESSED"
        else:
            delta = "same"
        print(f"{cid:<38} {a_str:<8} {b_str:<8} {delta}")
    sa = data_a.get("summary", {})
    sb = data_b.get("summary", {})
    print("-" * 70)
    print(
        f"Score: {sa.get('passed', 0)}/{sa.get('total', 0)} ({sa.get('pct', 0.0):.1f}%) -> "
        f"{sb.get('passed', 0)}/{sb.get('total', 0)} ({sb.get('pct', 0.0):.1f}%)\n"
    )
    return 0


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Run amaran-cli agent evaluations via agy.")
    parser.add_argument("--tag", default="run", help="Result tag name (saves results/<tag>.json)")
    parser.add_argument("--model", default=None, help="agy model name (overrides config.json)")
    parser.add_argument("--workers", type=int, default=None, help="Parallel worker count")
    parser.add_argument("--timeout", type=int, default=None, help="Per-case agy --print-timeout seconds")
    parser.add_argument("--case", action="append", default=[], help="Filter to specific case ID(s)")
    parser.add_argument("--keep-tmp", action="store_true", help="Keep temporary sandboxes after completion")
    parser.add_argument("--config", type=Path, default=DEFAULT_CONFIG_PATH, help="Path to config.json")
    parser.add_argument("--cases", type=Path, default=DEFAULT_CASES_PATH, help="Path to cases.json")
    parser.add_argument("--compare", nargs=2, type=Path, metavar=("BEFORE", "AFTER"), help="Compare two result JSONs")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(sys.argv[1:] if argv is None else argv)
    if args.compare:
        return compare_runs(args.compare[0], args.compare[1])

    cfg = load_config(args.config)
    all_cases = load_cases(args.cases)
    if args.case:
        wanted = set(args.case)
        cases = [c for c in all_cases if str(c["id"]) in wanted]
        missing = wanted - {str(c["id"]) for c in cases}
        if missing:
            print(f"Unknown case id(s): {', '.join(sorted(missing))}", file=sys.stderr)
            return 2
    else:
        cases = all_cases

    model = args.model or cfg.default_model
    workers = max(1, args.workers if args.workers is not None else cfg.workers)
    timeout_s = args.timeout if args.timeout is not None else cfg.print_timeout_seconds

    overlay_text = ""
    if cfg.system_overlay:
        overlay_path = REPO_ROOT / cfg.system_overlay
        if overlay_path.is_file():
            overlay_text = overlay_path.read_text(encoding="utf-8")

    print(f"Running {len(cases)} eval case(s) [tag={args.tag}, model={model}, workers={workers}, timeout={timeout_s}s]...")
    order = {str(c["id"]): i for i, c in enumerate(cases)}
    results: list[CaseResult] = []
    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = {
            pool.submit(run_single_case, case, cfg, model, timeout_s, args.keep_tmp, overlay_text): str(case["id"])
            for case in cases
        }
        for fut in as_completed(futures):
            res = fut.result()
            results.append(res)
            status_str = "PASS" if res.passed else "FAIL"
            print(f"  [{status_str}] {res.case_id} ({res.duration_seconds:.1f}s)")

    results.sort(key=lambda r: order[r.case_id])
    print_scoreboard(args.tag, model, results)

    passed = sum(1 for r in results if r.passed)
    total = len(results)
    pct = round((passed / total) * 100.0, 1) if total else 0.0

    results_dir = REPO_ROOT / cfg.results_dir
    results_dir.mkdir(parents=True, exist_ok=True)
    out_path = results_dir / f"{args.tag}.json"
    payload: dict[str, Any] = {
        "tag": args.tag,
        "model": model,
        "summary": {
            "passed": passed,
            "total": total,
            "pct": pct,
        },
        "cases": [
            {
                "id": r.case_id,
                "title": r.title,
                "history_pattern": r.history_pattern,
                "passed": r.passed,
                "duration_seconds": r.duration_seconds,
                "agy_status": r.agy_status,
                "num_turns": r.num_turns,
                "checks": [{"name": c.name, "passed": c.passed, "detail": c.detail} for c in r.checks],
                "failure_reasons": r.failure_reasons,
            }
            for r in results
        ],
    }
    out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    print(f"Saved results to {out_path.relative_to(REPO_ROOT)}")
    if args.keep_tmp:
        for r in results:
            if r.sandbox_kept:
                print(f"  kept sandbox ({r.case_id}): {r.sandbox_kept}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
