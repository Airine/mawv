#!/usr/bin/env python3
"""Run the formal warmed MAWV p95 benchmark against the OrbStack runner."""

from __future__ import annotations

import argparse
import json
import math
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time
from typing import Any


ROOT = Path(__file__).resolve().parents[1]


def run(
    command: list[str],
    *,
    input_text: str | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    environment = os.environ.copy()
    environment.pop("HERDR_ENV", None)
    environment.pop("HERDR_WORKSPACE_ID", None)
    result = subprocess.run(
        command,
        input=input_text,
        text=True,
        capture_output=True,
        check=False,
        env=environment,
    )
    if check and result.returncode != 0:
        raise RuntimeError(
            f"command failed ({result.returncode}): {' '.join(command)}\n"
            f"stdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )
    return result


def timed_run(command: list[str], *, input_text: str | None = None) -> tuple[float, subprocess.CompletedProcess[str]]:
    started = time.perf_counter_ns()
    result = run(command, input_text=input_text)
    duration_ms = (time.perf_counter_ns() - started) / 1_000_000
    return duration_ms, result


def mawv_call(cli: Path, *arguments: str, timed: bool = False) -> tuple[float, dict[str, Any]]:
    command = [str(cli), "--transport", "orb", "--json", *arguments]
    if timed:
        duration_ms, result = timed_run(command)
    else:
        result = run(command)
        duration_ms = 0.0
    try:
        payload = json.loads(result.stdout)
    except json.JSONDecodeError as error:
        raise RuntimeError(f"MAWV returned invalid JSON: {result.stdout!r}") from error
    if not payload.get("ok"):
        raise RuntimeError(f"MAWV request failed: {json.dumps(payload, ensure_ascii=False)}")
    return duration_ms, payload["result"]


def git(repository: Path, *arguments: str) -> str:
    return run(["git", "-C", str(repository), *arguments]).stdout.strip()


def nearest_rank(values: list[float], percentile: float) -> float:
    ordered = sorted(values)
    return ordered[max(0, math.ceil(percentile * len(ordered)) - 1)]


def summarize(values: list[float]) -> dict[str, float | int]:
    return {
        "samples": len(values),
        "min_ms": min(values),
        "p50_ms": nearest_rank(values, 0.50),
        "p95_ms": nearest_rank(values, 0.95),
        "max_ms": max(values),
        "mean_ms": statistics.fmean(values),
    }


def orb_output(*arguments: str) -> str:
    return run(["orb", "-m", "mawv", "-u", "root", *arguments]).stdout.strip()


def write_agent_files(workspace: str, agent: str, files_per_sample: int, token: str) -> None:
    program = """
from pathlib import Path
import os
import sys
root = Path(sys.argv[1]) / "bench" / sys.argv[2]
root.mkdir(parents=True, exist_ok=True)
for index in range(int(sys.argv[3])):
    path = root / f"file-{index:02d}.txt"
    path.write_text(f"{sys.argv[2]}:{index}:{sys.argv[4]}\\n", encoding="utf-8")
    os.chown(path, 1000, 1000)
os.chown(root, 1000, 1000)
"""
    run(
        [
            "orb",
            "-m",
            "mawv",
            "-u",
            "root",
            "python3",
            "-c",
            program,
            workspace,
            agent,
            str(files_per_sample),
            token,
        ]
    )


def measure_attach(cli: Path, mission: str, agent: str) -> float:
    _, result = mawv_call(cli, "agent", "benchmark-attach", "--mission", mission, "--agent", agent)
    return float(result["duration_ms"])


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--warmups", type=int, default=3)
    parser.add_argument("--files-per-sample", type=int, default=3)
    parser.add_argument("--threshold-ms", type=float, default=1_000.0)
    parser.add_argument("--cli", type=Path, default=ROOT / "target/debug/mawv")
    parser.add_argument(
        "--output",
        type=Path,
        default=ROOT / "docs/benchmarks/fixture-warmed-p95.json",
    )
    arguments = parser.parse_args()
    changed_file_count = (arguments.samples + arguments.warmups) * arguments.files_per_sample
    if arguments.samples < 20:
        parser.error("formal p95 runs require at least 20 measured samples")
    if changed_file_count > 100:
        parser.error("candidate view must contain at most 100 changed files")
    if not arguments.cli.is_file():
        parser.error(f"MAWV CLI does not exist: {arguments.cli}")

    work_root = Path(tempfile.mkdtemp(prefix="mawv-formal-benchmark-"))
    source = work_root / "source"
    shutil.copytree(ROOT / "fixtures/pnpm-fullstack", source)
    git(source, "init", "-q", "-b", "main")
    git(source, "config", "user.name", "MAWV benchmark")
    git(source, "config", "user.email", "benchmark@mawv.local")
    git(source, "add", "-A")
    git(source, "commit", "-q", "-m", "benchmark baseline")
    baseline = git(source, "rev-parse", "HEAD")
    initial_status = git(source, "status", "--porcelain=v1", "--untracked-files=all")

    stamp = str(int(time.time()))
    project_id = ""
    mission_id = ""
    open_agents: list[str] = []
    parent_view: str | None = None
    measured: dict[str, list[float]] = {
        "compose": [],
        "snapshot": [],
        "sandbox_attach": [],
        "runtime_delta": [],
        "runtime_prepare": [],
        "runtime_backup": [],
        "activation_total": [],
        "checkpoint": [],
    }
    raw_samples: list[dict[str, Any]] = []

    try:
        _, project = mawv_call(
            arguments.cli,
            "project",
            "init",
            "--name",
            f"formal-bench-{stamp}",
            "--source",
            str(source),
        )
        project_id = project["id"]
        _, mission = mawv_call(
            arguments.cli,
            "mission",
            "start",
            "--project",
            project_id,
            "--name",
            f"formal-bench-{stamp}",
        )
        mission_id = mission["id"]

        total = arguments.warmups + arguments.samples
        prepared_agents: list[tuple[int, bool, str, dict[str, Any]]] = []
        for index in range(total):
            is_warmup = index < arguments.warmups
            sample_index = index - arguments.warmups
            agent_name = f"{'warm' if is_warmup else 'sample'}-{max(index, sample_index):02d}"
            _, created = mawv_call(
                arguments.cli,
                "agent",
                "create",
                "--mission",
                mission_id,
                "--name",
                agent_name,
                "--scope",
                f"bench/{agent_name}/**",
            )
            prepared_agents.append((index, is_warmup, agent_name, created))
            open_agents.append(agent_name)

        for index, is_warmup, agent_name, created in prepared_agents:
            sample_index = index - arguments.warmups
            workspace = created["lease"]["merged_path"]
            attach_ms = measure_attach(arguments.cli, mission_id, agent_name)
            write_agent_files(workspace, agent_name, arguments.files_per_sample, stamp)
            checkpoint_ms, _ = mawv_call(
                arguments.cli,
                "agent",
                "checkpoint",
                "--mission",
                mission_id,
                "--agent",
                agent_name,
                timed=True,
            )
            proposal_arguments = [
                "view",
                "propose",
                "--mission",
                mission_id,
                "--agent",
                agent_name,
            ]
            if parent_view is not None:
                proposal_arguments.extend(["--parent-view", parent_view])
            compose_ms, view = mawv_call(arguments.cli, *proposal_arguments, timed=True)
            parent_view = view["id"]
            activation_ms, activation = mawv_call(
                arguments.cli,
                "view",
                "activate",
                "--mission",
                mission_id,
                "--view",
                parent_view,
                timed=True,
            )
            if activation["status"] != "green":
                raise RuntimeError(f"candidate did not become green: {activation}")
            timings = activation.get("phase_timings_ms", {})
            for required in ("snapshot", "runtime_prepare", "runtime_delta"):
                if required not in timings:
                    raise RuntimeError(f"daemon response omitted {required!r} timing")
            mawv_call(
                arguments.cli,
                "agent",
                "close",
                "--mission",
                mission_id,
                "--agent",
                agent_name,
            )
            open_agents.remove(agent_name)

            sample = {
                "ordinal": sample_index if not is_warmup else index,
                "warmup": is_warmup,
                "changed_files_in_candidate": (index + 1) * arguments.files_per_sample,
                "compose_ms": compose_ms,
                "snapshot_ms": timings["snapshot"],
                "sandbox_attach_ms": attach_ms,
                "runtime_delta_ms": timings["runtime_delta"],
                "runtime_prepare_ms": timings["runtime_prepare"],
                "runtime_backup_ms": timings.get("runtime_backup", 0.0),
                "activation_total_ms": activation_ms,
                "checkpoint_ms": checkpoint_ms,
            }
            raw_samples.append(sample)
            if not is_warmup:
                for metric in measured:
                    measured[metric].append(sample[f"{metric}_ms"])

        _, final = mawv_call(arguments.cli, "finalize", "--mission", mission_id)
        _, repeated_final = mawv_call(arguments.cli, "finalize", "--mission", mission_id)
        if final["reference"] != repeated_final["reference"]:
            raise RuntimeError("finalize was not idempotent")

        remote_main = orb_output(
            "git",
            "--git-dir",
            f"/var/lib/mawv/repos/{project_id}.git",
            "rev-parse",
            "refs/heads/main",
        )
        if remote_main != baseline:
            raise RuntimeError("runner main ref moved during benchmark")
        if git(source, "rev-parse", "HEAD") != baseline or git(
            source, "status", "--porcelain=v1", "--untracked-files=all"
        ) != initial_status:
            raise RuntimeError("host benchmark source changed")

        summaries = {metric: summarize(values) for metric, values in measured.items()}
        gated_metrics = ["compose", "snapshot", "sandbox_attach", "runtime_delta"]
        gates = {
            metric: summaries[metric]["p95_ms"] <= arguments.threshold_ms
            for metric in gated_metrics
        }
        report = {
            "schema": "mawv.benchmark.v1",
            "generated_at": int(time.time()),
            "environment": {
                "machine": "mawv",
                "os": orb_output("uname", "-srmo"),
                "git": orb_output("git", "--version"),
                "node": orb_output("node", "--version"),
                "pnpm": orb_output("pnpm", "--version"),
                "filesystem": orb_output("stat", "-f", "-c", "%T", "/var/lib/mawv"),
                "snapshot_backend": "btrfs",
                "sandbox_backend": "overlayfs+bubblewrap",
            },
            "parameters": {
                "warmups": arguments.warmups,
                "samples": arguments.samples,
                "files_per_sample": arguments.files_per_sample,
                "maximum_changed_files": changed_file_count,
                "threshold_ms": arguments.threshold_ms,
                "percentile_method": "nearest-rank",
            },
            "mission_id": mission_id,
            "project_id": project_id,
            "summaries": summaries,
            "gates": gates,
            "passed": all(gates.values()),
            "raw_samples": raw_samples,
        }
        arguments.output.parent.mkdir(parents=True, exist_ok=True)
        arguments.output.write_text(
            json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
        )
        print(json.dumps({"output": str(arguments.output), **report["gates"]}, indent=2))
        return 0 if report["passed"] else 2
    finally:
        for agent_name in open_agents:
            if mission_id:
                try:
                    mawv_call(
                        arguments.cli,
                        "agent",
                        "close",
                        "--mission",
                        mission_id,
                        "--agent",
                        agent_name,
                    )
                except Exception:
                    pass
        shutil.rmtree(work_root, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
