#!/usr/bin/env bash
set -euo pipefail

command -v jq >/dev/null || { echo "jq is required" >&2; exit 1; }
ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mawv-fixture.XXXXXX")"
cleanup() { chmod -R u+w "$ROOT" 2>/dev/null || true; rm -rf "$ROOT"; }
trap cleanup EXIT
SOURCE="$ROOT/source"
STATE="$ROOT/state"
cp -R fixtures/pnpm-fullstack "$SOURCE"

git -C "$SOURCE" init -q -b main
git -C "$SOURCE" config user.name "MAWV fixture"
git -C "$SOURCE" config user.email "fixture@mawv.local"
git -C "$SOURCE" add -A
git -C "$SOURCE" commit -q -m baseline
BASELINE="$(git -C "$SOURCE" rev-parse HEAD)"

cargo build -q -p mawv
MAWV="$PWD/target/debug/mawv"
call() { "$MAWV" --transport local --state-dir "$STATE" --json "$@"; }

PROJECT="$(call project init --name fixture --source "$SOURCE" | jq -r .result.id)"
MISSION="$(call mission start --project "$PROJECT" --name fullstack | jq -r .result.id)"

create_agent() {
  local name="$1" scope="$2" output
  output="$(call agent create --mission "$MISSION" --name "$name" --scope "$scope")"
  printf '%s\t%s\n' "$(jq -r .result.agent.capability <<<"$output")" "$(jq -r .result.lease.merged_path <<<"$output")"
}

IFS=$'\t' read -r FRONT_CAP FRONT_WORK < <(create_agent frontend 'apps/frontend/**')
IFS=$'\t' read -r BACK_CAP BACK_WORK < <(create_agent backend 'apps/backend/**')
IFS=$'\t' read -r CONTRACT_CAP CONTRACT_WORK < <(create_agent contracts 'packages/contracts/**')

printf '{"consumes":"user.v1","screen":"profile"}\n' > "$FRONT_WORK/apps/frontend/app.json"
printf '{"provides":"user.v1","handler":"profile"}\n' > "$BACK_WORK/apps/backend/api.json"
printf '{"name":"user.v1","fields":["id"]}\n' > "$CONTRACT_WORK/packages/contracts/user.json"

FRONT_CHECKPOINT="$(call agent checkpoint --mission "$MISSION" --agent frontend --capability "$FRONT_CAP")"
FRONT_REPEAT="$(call agent checkpoint --mission "$MISSION" --agent frontend --capability "$FRONT_CAP")"
test "$(jq -r .result.new_commit <<<"$FRONT_REPEAT")" = "$(jq -r .result.new_commit <<<"$FRONT_CHECKPOINT")"
jq -e '.result.unchanged == true' <<<"$FRONT_REPEAT" >/dev/null
call agent checkpoint --mission "$MISSION" --agent backend --capability "$BACK_CAP" >/dev/null
call agent checkpoint --mission "$MISSION" --agent contracts --capability "$CONTRACT_CAP" >/dev/null

VIEW1="$(call view propose --mission "$MISSION" --agent backend | jq -r .result.id)"
VIEW2="$(call view propose --mission "$MISSION" --parent-view "$VIEW1" --agent contracts | jq -r .result.id)"
VIEW3="$(call view propose --mission "$MISSION" --parent-view "$VIEW2" --agent frontend | jq -r .result.id)"
call view activate --mission "$MISSION" --view "$VIEW3" | jq -e '.result.status == "green"' >/dev/null
FINAL_REF="$(call finalize --mission "$MISSION" | jq -er .result.reference)"
test "$FINAL_REF" = "refs/mawv/integrations/fullstack"
test "$(call finalize --mission "$MISSION" | jq -er .result.reference)" = "$FINAL_REF"
call agent checkpoint --mission "$MISSION" --agent frontend --capability "$FRONT_CAP" \
  | jq -e '.ok == false and .error.code == "invalid_request"' >/dev/null

test "$(git --git-dir "$STATE/repos/$PROJECT.git" rev-parse refs/heads/main)" = "$BASELINE"
test "$(git -C "$SOURCE" rev-parse HEAD)" = "$BASELINE"
test -z "$(git -C "$SOURCE" status --short)"
echo "MAWV fixture E2E passed: $VIEW3"
