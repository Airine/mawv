# MAWV

MAWV (Multi-Agent Workspace View) composes private agent branches into
deterministic Git views, runs each agent in a scoped overlay sandbox, and gates
one shared runtime without touching the host checkout, `main`, or a remote.

This repository contains:

- `mawv`: macOS/Linux control-plane CLI with stable `mawv.v1` JSON envelopes.
- `mawvd`: Linux Unix-socket daemon and stdio bridge used through OrbStack.
- `mawv-core`: Git composition, two-index checkpoint, SQLite state, snapshots,
  activation validation, rollback, and finalization.
- `plugins/herdr-mawv`: Herdr 0.8+ manifest-only, out-of-process plugin.

## Safety properties

- A mission pins one baseline commit. Project import crosses the VM boundary as
  a Git bundle; the host working directory is never an agent mount.
- Each view fixes member commit OIDs. Later ref movement makes it stale.
- N-way composition creates deterministic two-parent synthetic commits between
  `git merge-tree --write-tree` steps. Conflicts are persisted but never
  materialized or manually repaired by the coordinator.
- Checkpoint hashes the sandbox against its immutable lower in one temporary
  index, validates every changed UTF-8 path, then transplants only that delta
  onto the old agent tip in a second index. `git update-ref` uses expected-old
  CAS.
- An attached Linux shell receives only a per-shell checkpoint proxy. Run
  `mawvd agent-checkpoint --message "..."` inside the sandbox; the proxy injects
  its capability and cannot dispatch view/runtime/admin operations.
- Activation is serialized by an ops lease. Build/typecheck/contract/smoke and
  health commands must pass before a view becomes green. Failure restores the
  previous active directory; failed restoration marks the mission degraded.
- v1 composes lockfile and migration changes but refuses activation with
  `derived_layer_required`. It does not pretend those derived layers are safe.
- `finalize` only creates `refs/mawv/integrations/<mission>` and is idempotent.

The sandbox prevents accidental cross-agent/host writes; it is not an
adversarial multi-tenant security boundary.

## Build and test

```sh
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Rust 1.97 is pinned. The portable backend allows Git and rollback tests on
macOS; Linux uses Btrfs read-only snapshots, OverlayFS, bubblewrap, and a Unix
socket daemon.

## Project configuration

Commit `.mawv.toml` before `project init`. See [`.mawv.example.toml`](.mawv.example.toml).
Glob matching is UTF-8, case-sensitive, and path-separator aware. Mission agent
assignments are daemon state, not source configuration. A changed path must
match exactly one agent scope unless a `shared_owners` rule assigns it.

## Local smoke flow

Use `--transport local` for development (it uses a portable copied sandbox on
macOS):

```sh
cargo build --workspace

mawv --transport local project init --name demo --source /path/to/repo
mawv --transport local mission open --project demo --name feature --goal "ship feature"
mawv --transport orb role attach --mission feature --role coordinator --runtime codex
mawv --transport orb role attach --mission feature --role ops --runtime codex
mawv --transport local agent create --mission feature \
  --name frontend --scope 'apps/web/**' --runtime codex

# On macOS the capability is stored in Keychain and is not printed. Local
# non-macOS development may still pass MAWV_AGENT_CAPABILITY explicitly.
mawv --transport local agent attach --mission feature --agent frontend
# Explicit compatibility entry point for an interactive VM shell:
mawv --transport local agent shell --mission feature --agent frontend
mawv --transport local agent checkpoint --mission feature --agent frontend
mawv --transport local view propose --mission feature --agent frontend
mawv --transport local view submit --mission feature --view <view-id>
mawv --transport local ops pending --mission feature
mawv --transport local ops activate --mission feature --view <view-id>
mawv --transport local ops status --mission feature
mawv --transport local ops logs --mission feature
mawv --transport local finalize --mission feature
```

Every command accepts `--json`. Expected errors use stable snake-case codes,
including `merge_conflict`, `scope_violation`, `ref_moved`, `stale_view`,
`unsupported_repo_feature`, `derived_layer_required`, `activation_failed`,
`rollback_failed`, `runner_unhealthy`, `permission_denied`,
`session_disconnected`, `runtime_not_active`, and `endpoint_unavailable`.

`view activate` and `view rollback` remain compatibility aliases. New clients
submit an immutable View and let Ops claim the persisted request. Claims use an
expiring lease; activation remains serialized by the runtime ops lock. Runtime
stdout/stderr is written to `runtime/<mission>/runtime.log`, and declared
endpoints must accept a loopback connection before activation becomes green.
Artifacts stay content-addressed in the audit store until an explicit
`mawv artifact export`.

## OrbStack runner

Build or obtain a Linux `mawvd` binary, then on macOS:

```sh
mawv runner bootstrap --daemon-binary ./mawvd-aarch64-unknown-linux-gnu
mawv runner doctor
```

Bootstrap creates an isolated Ubuntu 24.04 machine named `mawv`, installs Git,
bubblewrap, Btrfs tools, Node and pnpm, installs a Linux Codex executor whose
version exactly matches the host, creates a Btrfs state subvolume (or a
loop-backed Btrfs volume when the VM root is not Btrfs), and enables
`packaging/mawvd.service`. The CLI invokes `mawvd call` over `orb` stdio; no TCP
listener is exposed by the daemon. Interactive Codex/Pi sessions use an
ephemeral exec-server port reachable only as host `127.0.0.1` through
OrbStack's localhost forwarding; disconnects are surfaced as
`session_disconnected` and never fall back to host execution. Closing the host
controller also terminates and reaps its VM bubblewrap/exec-server process.

Coordinator and Ops also run as host Codex/Pi processes. Their Linux
executors mount `/workspace` read-only and expose only a role-scoped Unix
control socket. Coordinator may propose/submit/finalize but cannot activate;
Ops may claim/activate/rollback but cannot compose Views. A successful Ops
activation restarts its executor generation so the same host session reconnects
to the new read-only active runtime. Agent runtime selection (`codex` or `pi`)
is persisted and used when Herdr reconciles dynamic Agent tabs. Pi defaults to
the reference `kimi-coding/k3` adapter and can be overridden with
`MAWV_PI_PROVIDER` and `MAWV_PI_MODEL`; each attach uses an ephemeral isolated
Pi configuration directory with only the existing authentication file linked
in, so host settings and installed packages are not loaded.

Agent observer exports are mounted read-only with `nosuid,nodev,noexec` at
`~/OrbStack/mawv/home/<vm-user>/mawv-observers/<mission>/<agent>`. This path is
for humans and IDEs only; agent tools always enter the VM executor.

Use `--role-auth required` to require separate Coordinator/Ops credentials.
The VM stores only SHA-256 hashes, while macOS stores plaintext credentials in
Keychain. Rotate one with `mawv mission auth rotate --mission M --role ops`.

## Herdr

```sh
mawv herdr install
```

The command installs and links `herdr-plugin.toml`. Inside Herdr,
`mawv mission open` and `mawv mission reconcile` discover tabs by stable labels
and metadata, then idempotently create Coordinator, Ops, Runtime, and per-agent
tabs without persisting volatile pane IDs. Runtime follows the mission service
log rather than the daemon journal. `mawv herdr sync --mission <id>` reports
workspace metadata tokens through the Herdr socket CLI.

Host-only policy belongs in `~/.config/mawv/config.toml`; source configuration
cannot enable host tools. Setting `[security].require_role_auth = true` is a
host security floor and overrides a mission/project request for trusted-local
mode.

## Read-only visual console and audit

```sh
mawv console serve --mission <mission>
mawv audit verify --mission <mission>
mawv audit export --mission <mission> --output audit.json
```

The embedded, dependency-free console visualizes the real baseline → private
agent layers → deterministic merge chain → validation gates → shared runtime
flow and exposes a searchable audit timeline. It runs in the client process,
binds loopback only, rejects non-loopback `Host` authorities to prevent DNS
rebinding, and can call only the four `audit.*` read APIs; `mawvd` remains a
Unix-socket service inside the VM. Audit events are mission-attributed
and SHA-256 forward-chained; a same-database local head anchor detects accidental
tail truncation without claiming external attestation. Snapshots and exports
redact capabilities and daemon-owned host paths. See
[`docs/audit-console.md`](docs/audit-console.md) for commands,
the diagram-to-implementation mapping, and the explicit integrity limits.

## Benchmarks

With the OrbStack runner warmed and healthy:

```sh
python3 scripts/benchmark-orbstack.py
python3 scripts/real-project-trials.py
```

The formal harness uses three warm-ups and 30 measured samples with at most 99
changed files. See [`docs/benchmarks/2026-08-29.md`](docs/benchmarks/2026-08-29.md)
for the latest p95 and three-project trial report.

## State layout

`mawvd` keeps SQLite in WAL mode plus immutable audit artifacts:

```text
/var/lib/mawv/
  state.sqlite3
  repos/*.git
  config/*.toml
  snapshots/<tree>/
  sandboxes/<agent>/{upper,work,workspace,home,tmp,cache}
  # read-only host observer is exported separately under /home/<user>/mawv-observers
  runtime/<mission>/{active,runtime.json,runtime.pid,runtime.log,ops.lock}
  audit/{manifests,validation,artifacts/<sha256>}/
```

See `workspace-view-architecture.agent.final.md` for the corrected design and
explicit v1/non-v1 boundary.
