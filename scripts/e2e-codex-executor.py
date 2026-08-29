#!/usr/bin/env python3
"""Real OrbStack -> bubblewrap -> Codex exec-server smoke test.

The generated agent capability is kept in process memory and is never printed,
placed in argv, or exported through the environment.
"""

from __future__ import annotations

import base64
import argparse
import hashlib
import json
import os
import secrets
import shutil
import socket
import struct
import subprocess
import tempfile
import time
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]
MAWV = ROOT / "target" / "debug" / "mawv"


def run(*args: str, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    environment = os.environ.copy()
    environment.pop("HERDR_ENV", None)
    environment.pop("HERDR_WORKSPACE_ID", None)
    return subprocess.run(args, cwd=cwd, env=environment, text=True, capture_output=True, check=True)


def rpc_cli(*args: str) -> dict:
    result = run(str(MAWV), "--transport", "orb", "--json", *args)
    response = json.loads(result.stdout)
    if not response.get("ok"):
        raise RuntimeError(response.get("error"))
    return response["result"]


def daemon_rpc(command: str, params: dict) -> dict:
    request = json.dumps({
        "protocol": "mawv.v1", "request_id": secrets.token_hex(16),
        "command": command, "params": params,
    }) + "\n"
    result = subprocess.run(
        ["orb", "-m", "mawv", "-u", "root", "mawvd", "call",
         "--socket", "/run/mawv/mawvd.sock"],
        input=request, text=True, capture_output=True, check=True,
    )
    response = json.loads(result.stdout)
    if not response.get("ok"):
        raise RuntimeError(response.get("error"))
    return response["result"]


def read_exact(stream, size: int) -> bytes:
    result = bytearray()
    while len(result) < size:
        chunk = stream.read(size - len(result))
        if not chunk:
            raise EOFError("executor tunnel closed")
        result.extend(chunk)
    return bytes(result)


def send_frame(stream, payload: dict) -> None:
    data = json.dumps(payload, separators=(",", ":")).encode()
    mask = secrets.token_bytes(4)
    length = len(data)
    if length < 126:
        header = bytes((0x81, 0x80 | length))
    elif length <= 0xFFFF:
        header = bytes((0x81, 0xFE)) + struct.pack("!H", length)
    else:
        header = bytes((0x81, 0xFF)) + struct.pack("!Q", length)
    masked = bytes(value ^ mask[index % 4] for index, value in enumerate(data))
    stream.write(header + mask + masked)
    stream.flush()


def read_frame(stream) -> dict:
    first, second = read_exact(stream, 2)
    opcode = first & 0x0F
    length = second & 0x7F
    if length == 126:
        length = struct.unpack("!H", read_exact(stream, 2))[0]
    elif length == 127:
        length = struct.unpack("!Q", read_exact(stream, 8))[0]
    mask = read_exact(stream, 4) if second & 0x80 else b""
    payload = read_exact(stream, length)
    if mask:
        payload = bytes(value ^ mask[index % 4] for index, value in enumerate(payload))
    if opcode == 0x8:
        raise EOFError("executor sent a close frame")
    if opcode != 0x1:
        return read_frame(stream)
    return json.loads(payload)


def wait_for(stream, predicate) -> dict:
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        message = read_frame(stream)
        if predicate(message):
            return message
    raise TimeoutError("executor response timed out")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--pi", action="store_true", help="also run the real host Pi adapter")
    parser.add_argument("--role", choices=["coordinator", "ops"], help="exercise a read-only role executor")
    options = parser.parse_args()
    if not MAWV.is_file():
        raise SystemExit("build target/debug/mawv first")
    with tempfile.TemporaryDirectory(prefix="mawv-codex-e2e-") as directory:
        source = Path(directory) / "source"
        shutil.copytree(ROOT / "fixtures" / "pnpm-fullstack", source)
        run("git", "init", "-b", "main", cwd=source)
        run("git", "config", "user.name", "MAWV E2E", cwd=source)
        run("git", "config", "user.email", "mawv-e2e@example.invalid", cwd=source)
        run("git", "add", "-A", cwd=source)
        run("git", "commit", "-m", "fixture", cwd=source)
        suffix = str(int(time.time()))
        project = f"executor-e2e-{suffix}"
        mission = f"executor-e2e-{suffix}"
        rpc_cli("project", "init", "--name", project, "--source", str(source))
        rpc_cli("mission", "open", "--project", project, "--name", mission)
        capability = None
        if not options.role:
            created = daemon_rpc("agent.create", {
                "mission": mission, "name": "codex", "scopes": ["**"],
                "runtime": "pi" if options.pi else "codex",
            })
            capability = created.pop("capability")
        reservation = socket.socket()
        reservation.bind(("127.0.0.1", 0))
        port = reservation.getsockname()[1]
        reservation.close()
        serve_command = ["orb", "-m", "mawv", "-u", "root", "mawvd"]
        if options.role:
            serve_command += ["role-exec-serve", "--state-dir", "/var/lib/mawv",
                              "--mission", mission, "--role", options.role, "--port", str(port)]
        else:
            serve_command += ["agent-exec-serve", "--state-dir", "/var/lib/mawv",
                              "--mission", mission, "--agent", "codex", "--port", str(port)]
        process = subprocess.Popen(
            serve_command,
            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
        )
        assert process.stdin is not None
        process.stdin.write(json.dumps({
            "capability": capability,
            "credential": None,
            "session_id": f"e2e-{secrets.token_hex(16)}",
            "runtime": "pi" if options.pi else "codex",
            "generation": 1,
        }).encode() + b"\n")
        process.stdin.flush()
        if options.pi:
            # Do not probe the exec-server with a bare TCP connection: it treats
            # an incomplete WebSocket upgrade as a client disconnect. The Pi
            # adapter already performs bounded WebSocket connection retries.
            if process.poll() is not None:
                raise RuntimeError(process.stderr.read().decode("utf-8", "replace"))
            environment = os.environ.copy()
            environment["MAWV_EXECUTOR_URL"] = f"ws://127.0.0.1:{port}"
            environment["MAWV_EXECUTOR_DEBUG"] = "1"
            pi_dir = Path(directory) / "pi-agent"
            pi_dir.mkdir()
            pi_auth = Path.home() / ".pi" / "agent" / "auth.json"
            if pi_auth.is_file():
                (pi_dir / "auth.json").symlink_to(pi_auth)
            environment["PI_CODING_AGENT_DIR"] = str(pi_dir)
            pi_process = subprocess.Popen(
                ["pi", "--provider", "kimi-coding", "--model", "k3",
                 "--no-builtin-tools", "--no-extensions", "--extension",
                 str(ROOT / "plugins" / "pi-mawv-executor" / "index.ts"),
                 "--no-skills", "--no-prompt-templates", "--no-themes",
                 "--no-context-files", "--no-approve", "--no-session",
                 "--tools", "read,edit,write,grep,find,ls,bash", "--print",
                 "Use the bash tool to run exactly: printf 'PI_CWD=%s\\n' \"$PWD\"; uname -s. Return its output verbatim."],
                cwd="/", env=environment, text=True,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
            pi_output, pi_error = pi_process.communicate(timeout=120)
            if pi_process.returncode != 0:
                raise RuntimeError(f"host Pi failed: {pi_error}\n{pi_output}")
            if "PI_CWD=/workspace" not in pi_output or "Linux" not in pi_output:
                daemon_error = ""
                if process.poll() is not None and process.stderr is not None:
                    daemon_error = process.stderr.read().decode("utf-8", "replace")
                raise AssertionError(
                    f"unexpected Pi adapter output: {pi_output!r}\n{pi_error}"
                    f"\nrole executor exit={process.poll()} stderr={daemon_error}"
                )
            process.terminate()
            process.wait(timeout=5)
            print(json.dumps({"ok": True, "host": "macos", "executor": "linux", "cwd": "/workspace", "pi_host_pid": pi_process.pid}))
            return
        connection = None
        for _ in range(150):
            try:
                connection = socket.create_connection(("127.0.0.1", port), timeout=0.25)
                break
            except OSError:
                if process.poll() is not None:
                    raise RuntimeError(process.stderr.read().decode("utf-8", "replace"))
                time.sleep(0.05)
        if connection is None:
            raise TimeoutError("OrbStack did not forward the executor port")
        stream = connection.makefile("rwb", buffering=0)
        websocket_key = base64.b64encode(secrets.token_bytes(16)).decode()
        request = (
            "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\n"
            f"Connection: Upgrade\r\nSec-WebSocket-Key: {websocket_key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        ).encode()
        stream.write(request)
        headers = bytearray()
        while not headers.endswith(b"\r\n\r\n"):
            headers.extend(read_exact(stream, 1))
        if not headers.startswith(b"HTTP/1.1 101"):
            raise RuntimeError(headers.decode("utf-8", "replace"))
        expected_accept = base64.b64encode(
            hashlib.sha1((websocket_key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        )
        if expected_accept.lower() not in headers.lower():
            raise RuntimeError("invalid WebSocket accept response")

        send_frame(stream, {"id": 1, "method": "initialize", "params": {"clientName": "mawv-e2e"}})
        initialized = wait_for(stream, lambda message: message.get("id") == 1)
        cwd = initialized["result"]["environmentInfo"]["cwd"]
        if cwd != "file:///workspace":
            raise AssertionError(f"unexpected executor cwd: {cwd}")
        send_frame(stream, {"method": "initialized", "params": {}})
        probe = ("printf 'cwd=%s\\n' \"$PWD\"; test ! -w /workspace; "
                 "mawvd role-call --command mission.status --params-json '{}'; "
                 "mawvd role-call --command ops.pending --params-json '{}'" if options.role == "coordinator"
                 else ("printf 'cwd=%s\\n' \"$PWD\"; test ! -w /workspace; "
                       "mawvd role-call --command mission.status --params-json '{}'" if options.role
                       else "printf 'cwd=%s\\n' \"$PWD\"; uname -s"))
        send_frame(stream, {"id": 2, "method": "process/start", "params": {
            "processId": "probe", "argv": ["bash", "-lc", probe],
            "cwd": "file:///workspace", "env": {"PATH": "/usr/local/bin:/usr/bin:/bin"},
            "tty": False, "pipeStdin": False, "arg0": None,
        }})
        wait_for(stream, lambda message: message.get("id") == 2)
        output = bytearray()
        while True:
            message = read_frame(stream)
            if message.get("method") == "process/output":
                output.extend(base64.b64decode(message["params"]["chunk"]))
            if message.get("method") == "process/exited":
                if message["params"]["exitCode"] != 0:
                    raise AssertionError(message)
                break
        text = output.decode("utf-8", "replace")
        if options.role:
            if "cwd=/workspace" not in text or '"ok":true' not in text:
                raise AssertionError(f"unexpected role executor output: {text!r}")
            if options.role == "coordinator" and "permission_denied" not in text:
                raise AssertionError(f"coordinator crossed role boundary: {text!r}")
        elif "cwd=/workspace" not in text or "Linux" not in text:
            raise AssertionError(f"unexpected executor output: {text!r}")
        connection.close()
        process.terminate()
        process.wait(timeout=5)
        print(json.dumps({"ok": True, "host": "macos", "executor": "linux", "cwd": "/workspace", "role": options.role}))


if __name__ == "__main__":
    main()
