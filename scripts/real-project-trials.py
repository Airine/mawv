#!/usr/bin/env python3
"""Run non-invasive MAWV trials against selected local Git repositories."""

from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import time
from typing import Any


ROOT = Path(__file__).resolve().parents[1]
DEFAULT_PROJECTS = [
    Path.home() / "Documents/herdr-web",
    Path.home() / "Documents/nerva-fs",
    Path.home() / "Documents/orca-quant",
]

PROFILES = {
    "herdr-web": {
        "manifest": "package.json",
        "validation": "node --check bridge/src/herdr-wire.js && test -f app/package.json",
    },
    "nerva-fs": {
        "manifest": "go.mod",
        "validation": "grep -q '^module ' go.mod && test -d cmd && test -d pkg",
    },
    "orca-quant": {
        "manifest": "package.json",
        "validation": "node --check .github/scripts/check-root-directory-entries.mjs && test -d src",
    },
}


def run(
    command: list[str],
    *,
    input_text: str | None = None,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        command,
        input=input_text,
        text=True,
        capture_output=True,
        check=False,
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
    return (time.perf_counter_ns() - started) / 1_000_000, result


def git(repository: Path, *arguments: str) -> str:
    return run(["git", "-C", str(repository), *arguments]).stdout.strip()


def mawv_request(
    cli: Path, *arguments: str, timed: bool = False
) -> tuple[float, dict[str, Any]]:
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
    return duration_ms, payload


def mawv_call(cli: Path, *arguments: str, timed: bool = False) -> tuple[float, dict[str, Any]]:
    duration_ms, payload = mawv_request(cli, *arguments, timed=timed)
    if not payload.get("ok"):
        raise RuntimeError(f"MAWV request failed: {json.dumps(payload, ensure_ascii=False)}")
    return duration_ms, payload["result"]


def orb_output(*arguments: str) -> str:
    return run(["orb", "-m", "mawv", "-u", "root", *arguments]).stdout.strip()


def hash_text(value: str) -> str:
    return hashlib.sha256(value.encode()).hexdigest()


def tracked_paths(repository: Path) -> list[str]:
    output = run(["git", "-C", str(repository), "ls-files", "-z"]).stdout
    return [path for path in output.split("\0") if path]


def find_lockfile(repository: Path) -> str:
    candidates = [
        "pnpm-lock.yaml",
        "package-lock.json",
        "yarn.lock",
        "Cargo.lock",
        "go.sum",
    ]
    paths = tracked_paths(repository)
    for candidate in candidates:
        direct = [path for path in paths if path == candidate]
        if direct:
            return direct[0]
    for candidate in candidates:
        nested = [path for path in paths if path.endswith(f"/{candidate}")]
        if nested:
            return nested[0]
    raise RuntimeError("trial project has no supported lockfile")


def make_config(profile: dict[str, str]) -> str:
    validation = json.dumps(profile["validation"])
    return f"""[[validation]]
name = "real-project-structure"
kind = "contract"
command = {validation}
timeout_seconds = 120

[[validation]]
name = "real-project-smoke"
kind = "smoke"
command = "test -f {profile['manifest']}"
timeout_seconds = 30

[scope]
reserved_paths = [".mawv.toml", ".git/**"]

[derived]
lockfiles = ["pnpm-lock.yaml", "**/pnpm-lock.yaml", "package-lock.json", "**/package-lock.json", "yarn.lock", "**/yarn.lock", "Cargo.lock", "**/Cargo.lock", "go.sum", "**/go.sum"]
migrations = ["**/migrations/**", "**/prisma/migrations/**"]
"""


def vm_file(action: str, workspace: str, relative: str, content: str = "") -> None:
    program = """
from pathlib import Path
import os
import sys
action, root, relative, content = sys.argv[1:]
path = Path(root) / relative
if action == "write":
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    os.chown(path, 1000, 1000)
elif action == "append":
    with path.open("a", encoding="utf-8") as handle:
        handle.write(content)
    os.chown(path, 1000, 1000)
elif action == "unlink":
    path.unlink()
else:
    raise SystemExit(f"unknown action: {action}")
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
            action,
            workspace,
            relative,
            content,
        ]
    )


def measure_attach(mission: str, agent: str, capability: str) -> float:
    duration_ms, _ = timed_run(
        [
            "orb",
            "-m",
            "mawv",
            "-u",
            "root",
            "mawvd",
            "agent-shell",
            "--mission",
            mission,
            "--agent",
            agent,
        ],
        input_text=json.dumps({"capability": capability})
        + "\nset -e\ntest ! -e /var/lib/mawv\ntest -w /workspace\nexit\n",
    )
    return duration_ms


def branch_oid(project_id: str, branch: str) -> str:
    return orb_output(
        "git",
        "--git-dir",
        f"/var/lib/mawv/repos/{project_id}.git",
        "rev-parse",
        branch,
    )


def run_trial(cli: Path, repository: Path, ordinal: int) -> dict[str, Any]:
    profile = PROFILES.get(repository.name)
    if profile is None:
        raise RuntimeError(f"no validation profile for {repository.name}")
    if not (repository / ".git").exists():
        raise RuntimeError(f"not a Git repository: {repository}")

    original_head = git(repository, "rev-parse", "HEAD")
    original_branch = git(repository, "branch", "--show-current")
    original_status = git(repository, "status", "--porcelain=v1", "--untracked-files=all")
    original_remotes = git(repository, "remote", "-v")
    tracked_count = len(tracked_paths(repository))
    lockfile = find_lockfile(repository)

    temporary_root = Path(tempfile.mkdtemp(prefix=f"mawv-real-{repository.name}-"))
    clone = temporary_root / "source"
    active_agents: list[tuple[str, str]] = []
    mission_id = ""
    project_id = ""
    try:
        archive = temporary_root / "source.tar"
        run(
            [
                "git",
                "-C",
                str(repository),
                "archive",
                "--format=tar",
                f"--output={archive}",
                "HEAD",
            ]
        )
        clone.mkdir()
        with tarfile.open(archive) as source_archive:
            source_archive.extractall(clone, filter="data")
        git(clone, "init", "-q", "-b", "trial-baseline")
        git(clone, "config", "user.name", "MAWV real-project trial")
        git(clone, "config", "user.email", "trial@mawv.local")
        git(clone, "add", "-A")
        git(clone, "commit", "-q", "-m", f"snapshot: {original_head}")
        clone_branch = git(clone, "branch", "--show-current")
        (clone / ".mawv.toml").write_text(make_config(profile), encoding="utf-8")
        git(clone, "add", ".mawv.toml")
        git(clone, "commit", "-q", "-m", "chore: add isolated MAWV trial config")
        imported_baseline = git(clone, "rev-parse", "HEAD")
        stamp = f"{int(time.time())}-{ordinal}"

        import_ms, project_payload = mawv_call(
            cli,
            "project",
            "init",
            "--name",
            f"trial-{repository.name}-{stamp}",
            "--source",
            str(clone),
            timed=True,
        )
        project_id = project_payload["id"]
        _, mission = mawv_call(
            cli,
            "mission",
            "start",
            "--project",
            project_id,
            "--name",
            f"trial-{repository.name}-{stamp}",
        )
        mission_id = mission["id"]

        agents: dict[str, dict[str, Any]] = {}
        create_times: dict[str, float] = {}
        for name, scope in [
            ("alpha", "mawv-trial/alpha/**"),
            ("beta", "mawv-trial/beta/**"),
            ("dependencies", lockfile),
        ]:
            create_ms, created = mawv_call(
                cli,
                "agent",
                "create",
                "--mission",
                mission_id,
                "--name",
                name,
                "--scope",
                scope,
                timed=True,
            )
            agents[name] = created
            create_times[name] = create_ms
            active_agents.append((name, created["agent"]["capability"]))

        attach_times = {
            name: measure_attach(mission_id, name, agents[name]["agent"]["capability"])
            for name in ("alpha", "beta")
        }

        alpha = agents["alpha"]
        alpha_workspace = alpha["lease"]["merged_path"]
        vm_file(
            "write",
            alpha_workspace,
            "mawv-trial/alpha/result.txt",
            f"alpha clean change {stamp}\n",
        )
        vm_file("write", alpha_workspace, "scope-escape.txt", "must be rejected\n")
        alpha_branch = alpha["agent"]["branch"]
        before_violation = branch_oid(project_id, alpha_branch)
        _, violation = mawv_request(
            cli,
            "agent",
            "checkpoint",
            "--mission",
            mission_id,
            "--agent",
            "alpha",
            "--capability",
            alpha["agent"]["capability"],
        )
        after_violation = branch_oid(project_id, alpha_branch)
        scope_guard = (
            not violation.get("ok")
            and violation.get("error", {}).get("code") == "scope_violation"
            and before_violation == after_violation
        )
        if not scope_guard:
            raise RuntimeError(f"scope violation gate failed: {violation}")
        vm_file("unlink", alpha_workspace, "scope-escape.txt")
        alpha_checkpoint_ms, _ = mawv_call(
            cli,
            "agent",
            "checkpoint",
            "--mission",
            mission_id,
            "--agent",
            "alpha",
            "--capability",
            alpha["agent"]["capability"],
            timed=True,
        )
        alpha_compose_ms, alpha_view = mawv_call(
            cli,
            "view",
            "propose",
            "--mission",
            mission_id,
            "--agent",
            "alpha",
            timed=True,
        )
        alpha_activation_ms, alpha_activation = mawv_call(
            cli,
            "view",
            "activate",
            "--mission",
            mission_id,
            "--view",
            alpha_view["id"],
            timed=True,
        )

        beta = agents["beta"]
        beta_workspace = beta["lease"]["merged_path"]
        vm_file(
            "write",
            beta_workspace,
            "mawv-trial/beta/result.txt",
            f"beta clean change {stamp}\n",
        )
        beta_checkpoint_ms, _ = mawv_call(
            cli,
            "agent",
            "checkpoint",
            "--mission",
            mission_id,
            "--agent",
            "beta",
            "--capability",
            beta["agent"]["capability"],
            timed=True,
        )
        beta_compose_ms, beta_view = mawv_call(
            cli,
            "view",
            "propose",
            "--mission",
            mission_id,
            "--parent-view",
            alpha_view["id"],
            "--agent",
            "beta",
            timed=True,
        )
        beta_activation_ms, beta_activation = mawv_call(
            cli,
            "view",
            "activate",
            "--mission",
            mission_id,
            "--view",
            beta_view["id"],
            timed=True,
        )

        dependencies = agents["dependencies"]
        vm_file(
            "append",
            dependencies["lease"]["merged_path"],
            lockfile,
            "\n# mawv derived-layer trial\n",
        )
        dependency_checkpoint_ms, _ = mawv_call(
            cli,
            "agent",
            "checkpoint",
            "--mission",
            mission_id,
            "--agent",
            "dependencies",
            "--capability",
            dependencies["agent"]["capability"],
            timed=True,
        )
        dependency_compose_ms, dependency_view = mawv_call(
            cli,
            "view",
            "propose",
            "--mission",
            mission_id,
            "--parent-view",
            beta_view["id"],
            "--agent",
            "dependencies",
            timed=True,
        )
        dependency_activation_ms, derived_response = mawv_request(
            cli,
            "view",
            "activate",
            "--mission",
            mission_id,
            "--view",
            dependency_view["id"],
            timed=True,
        )
        derived_guard = (
            not derived_response.get("ok")
            and derived_response.get("error", {}).get("code") == "derived_layer_required"
        )
        if not derived_guard:
            raise RuntimeError(f"derived-layer gate failed: {derived_response}")

        for name, capability in list(active_agents):
            mawv_call(
                cli,
                "agent",
                "close",
                "--mission",
                mission_id,
                "--agent",
                name,
                "--capability",
                capability,
            )
            active_agents.remove((name, capability))

        _, final = mawv_call(cli, "finalize", "--mission", mission_id)
        _, final_again = mawv_call(cli, "finalize", "--mission", mission_id)
        if final["reference"] != final_again["reference"]:
            raise RuntimeError("finalize was not idempotent")
        imported_branch = branch_oid(project_id, f"refs/heads/{clone_branch}")
        if imported_branch != imported_baseline:
            raise RuntimeError("imported source branch moved")

        current_head = git(repository, "rev-parse", "HEAD")
        current_status = git(repository, "status", "--porcelain=v1", "--untracked-files=all")
        current_remotes = git(repository, "remote", "-v")
        host_unchanged = (
            current_head == original_head
            and current_status == original_status
            and current_remotes == original_remotes
        )
        if not host_unchanged:
            raise RuntimeError("original project changed during isolated trial")

        return {
            "name": repository.name,
            "path": str(repository),
            "status": "passed",
            "language_profile": profile["manifest"],
            "original_head": original_head,
            "original_branch": original_branch or "detached",
            "original_status_sha256": hash_text(original_status),
            "tracked_files": tracked_count,
            "source_mode": "archived_head_snapshot",
            "lockfile": lockfile,
            "host_unchanged": host_unchanged,
            "scope_violation_rejected_without_ref_move": scope_guard,
            "derived_layer_required": derived_guard,
            "clean_proposals": 3,
            "merge_conflicts": 0,
            "validation_commands": [profile["validation"], f"test -f {profile['manifest']}"],
            "timings_ms": {
                "project_import": import_ms,
                "agent_create": create_times,
                "sandbox_attach": attach_times,
                "checkpoint": {
                    "alpha": alpha_checkpoint_ms,
                    "beta": beta_checkpoint_ms,
                    "dependencies": dependency_checkpoint_ms,
                },
                "compose": {
                    "alpha": alpha_compose_ms,
                    "beta": beta_compose_ms,
                    "dependencies": dependency_compose_ms,
                },
                "activation_total": {
                    "alpha": alpha_activation_ms,
                    "beta": beta_activation_ms,
                    "dependencies_blocked": dependency_activation_ms,
                },
                "activation_phases": {
                    "alpha": alpha_activation.get("phase_timings_ms", {}),
                    "beta": beta_activation.get("phase_timings_ms", {}),
                },
            },
            "green_view": beta_view["id"],
            "final_reference": final["reference"],
            "project_id": project_id,
            "mission_id": mission_id,
        }
    finally:
        for name, capability in active_agents:
            if mission_id:
                try:
                    mawv_call(
                        cli,
                        "agent",
                        "close",
                        "--mission",
                        mission_id,
                        "--agent",
                        name,
                        "--capability",
                        capability,
                    )
                except Exception:
                    pass
        shutil.rmtree(temporary_root, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("projects", nargs="*", type=Path, default=DEFAULT_PROJECTS)
    parser.add_argument("--cli", type=Path, default=ROOT / "target/debug/mawv")
    parser.add_argument(
        "--output",
        type=Path,
        default=ROOT / "docs/benchmarks/real-project-trials.json",
    )
    arguments = parser.parse_args()
    if len(arguments.projects) < 2 or len(arguments.projects) > 3:
        parser.error("select two or three real projects")

    results: list[dict[str, Any]] = []
    for ordinal, repository in enumerate(arguments.projects):
        try:
            result = run_trial(arguments.cli, repository.resolve(), ordinal)
        except Exception as error:
            result = {
                "name": repository.name,
                "path": str(repository),
                "status": "failed",
                "error": str(error),
            }
        results.append(result)
        print(json.dumps(result, ensure_ascii=False, indent=2))

    report = {
        "schema": "mawv.real-project-trials.v1",
        "generated_at": int(time.time()),
        "environment": {
            "machine": "mawv",
            "os": orb_output("uname", "-srmo"),
            "git": orb_output("git", "--version"),
            "filesystem": orb_output("stat", "-f", "-c", "%T", "/var/lib/mawv"),
        },
        "projects": results,
        "passed": all(result["status"] == "passed" for result in results),
    }
    arguments.output.parent.mkdir(parents=True, exist_ok=True)
    arguments.output.write_text(
        json.dumps(report, indent=2, ensure_ascii=False) + "\n", encoding="utf-8"
    )
    return 0 if report["passed"] else 2


if __name__ == "__main__":
    raise SystemExit(main())
