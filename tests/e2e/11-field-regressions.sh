#!/usr/bin/env bash
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
# What field use of 0.1.21 found: a custom service's URL, data a recreated checkout inherited,
# a service process the supervisor lost, and results too long for agents.
mkdir -p "$W/appR"
cd "$W/appR" || exit 1
git init -q
cat >stack.toml <<EOF
[[use]]
bundle = "path:$EX/bundles/pybase"

[services.api]
run = "exec python3 -m http.server \$PORT --bind 127.0.0.1"
ready_cmd = "curl -fsS http://127.0.0.1:\$PORT/ >/dev/null"

[tasks.url]
run = 'curl -fsS "\$API_URL/" >/dev/null && printf %s "\$API_URL"'

[tasks.url_listing_service]
run = 'printf %s "\$API_URL"'
services = ["api"]
EOF
stack compile >/dev/null

echo 'Services start and verify, and the result is one check per service'
stack up --json >"$T/up-appR.json"
assert_json '.ok and ([.data.checks[].service] | sort) == ["api", "postgres", "redis"] and all(.data.checks[]; .ready)' "$T/up-appR.json"
assert_json '.data.session | keys == ["id", "started_at"]' "$T/up-appR.json"
(( $(wc -c <"$T/up-appR.json") < 2200 )) || fail "up result is $(wc -c <"$T/up-appR.json") bytes"

echo "A custom service's URL is its loopback address and answers"
port=$(checked api port "$T/up-appR.json")
url=$(stack exec --require api -- sh -c 'curl -fsS "$API_URL/" >/dev/null && printf %s "$API_URL"')
[[ "$url" == "http://127.0.0.1:$port" ]] || fail "API_URL is $url"

echo 'Tasks see the same loopback URL as exec, through the CLI and MCP'
[[ "$(stack run url)" == "$url" ]] || fail "stack run url: $(stack run url 2>&1)"
[[ "$(stack run url_listing_service)" == "$url" ]] || fail "a task listing the service: $(stack run url_listing_service 2>&1)"
echo '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"stack_run","arguments":{"dir":"'"$PWD"'","task":"url"}}}' | stack mcp >"$T/mcp-run-url.out"
jq -se --arg url "$url" 'length == 1 and (.[0].result.structuredContent.data | .exit_code == 0 and .stdout == $url)' "$T/mcp-run-url.out" >/dev/null \
  || fail "MCP stack_run: $(cat "$T/mcp-run-url.out")"

echo 'Services carry the checkout token; commands do not'
sup_dir=$(jq -r '.provider.state_dir' .stack/session.json)
token=$(jq -r '.token' "$sup_dir/state.json")
[[ ${#token} -eq 32 ]] || fail "no token in supervisor state: $token"
pg_pid=$(checked postgres pid "$T/up-appR.json")
ps eww -p "$pg_pid" | grep -q "STACK_CHECKOUT_TOKEN=$token" || fail 'postgres does not carry the checkout token'
if stack exec -- env | grep -q STACK_CHECKOUT_TOKEN; then fail 'a command received the checkout token'; fi

echo 'The same checkout keeps its data across down and up'
stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -qc "create table note (v text); insert into note values ('\''previous checkout'\'')"'
stack down --json >"$T/down-appR.json"
assert_json '.ok and .data.confirmed' "$T/down-appR.json"
stack up --json >"$T/up-appR2.json"
assert_json '.ok and (.data.warnings == null)' "$T/up-appR2.json"
[[ "$(stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -Atc "select v from note"')" == 'previous checkout' ]] || fail 'data lost across a restart'
stack down >/dev/null

echo 'A checkout recreated at the same path starts empty; the old data is moved aside, not deleted'
cd "$W" || exit 1
mv appR appR-old   # held, so the new directory cannot reuse its inode
cp -R appR-old appR
rm -rf appR/.stack
cd "$W/appR" || exit 1
stack up --json >"$T/up-recreated.json"
assert_json '.ok and (.data.warnings | length == 2) and all(.data.warnings[]; test("moved to .*replaced-"))' "$T/up-recreated.json"
if stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -Atc "select v from note"' 2>/dev/null; then fail 'the recreated checkout inherited the old data'; fi
moved=$(jq -r '.data.warnings[] | select(startswith("postgres:")) | capture("moved to (?<p>.*); ").p' "$T/up-recreated.json")
[[ -f "$moved/PG_VERSION" ]] || fail "old Postgres data not kept at $moved"
# Capture the recreated checkout's token and pinned python before stopping its supervisor.
sup_dir=$(jq -r '.provider.state_dir' .stack/session.json)
token=$(jq -r '.token' "$sup_dir/state.json")
[[ ${#token} -eq 32 ]] || fail "no token for recreated checkout: $token"
py_bin=$(stack exec -- which python3)
stack down >/dev/null

echo "A service process of this checkout that nothing recorded is stopped by up, not called foreign"
# Launch directly (not via `stack exec`, whose command mark intentionally exempts commands).
STACK_CHECKOUT_TOKEN="$token" "$py_bin" -m http.server "$port" --bind 127.0.0.1 >/dev/null 2>&1 &
stray=$!
trap 'kill -9 "$stray" 2>/dev/null || true' EXIT
for _ in $(seq 50); do (exec 3<>/dev/tcp/127.0.0.1/"$port") 2>/dev/null && break; sleep 0.1; done
stack up --json >"$T/up-stray.json"
jq -e --argjson pid "$stray" '.ok and any(.data.steps[]; .step == "stop_previous" and any(.detail.stopped[]; .pid == $pid and .unrecorded))' "$T/up-stray.json" >/dev/null || fail "stray: $(cat "$T/up-stray.json")"
assert_dead "$stray"
trap - EXIT
assert_json 'all(.data.checks[]; .ready)' "$T/up-stray.json"
stack down --json >"$T/down-stray.json"
assert_json '.ok and .data.confirmed and (.data.conflicts == null)' "$T/down-stray.json"
# shellcheck disable=SC2046
assert_dead $(recorded_pids "$T/up-stray.json")
cd "$W" && rm -rf appR-old

echo "A service waiting for one declared after it still starts, though each start holds the start lock until ready"
mkdir -p "$W/appT"
cd "$W/appT" || exit 1
git init -q
cat >stack.toml <<'TOML'
[tools]
python = "3.13"

[services.first]
run = "while [ ! -e second-up ]; do sleep 0.2; done; exec python3 -m http.server $PORT --bind 127.0.0.1"
ready_cmd = "curl -fsS http://127.0.0.1:$PORT/ >/dev/null"

[services.second]
run = "touch second-up && exec python3 -m http.server $PORT --bind 127.0.0.1"
ready_cmd = "curl -fsS http://127.0.0.1:$PORT/ >/dev/null"
TOML
stack compile >/dev/null
stack up --timeout 2m --json >"$T/up-appT.json" || fail "reverse dependency: $(cat "$T/up-appT.json")"
assert_json '.ok and all(.data.checks[]; .ready)' "$T/up-appT.json"
stack down --json >"$T/down-appT.json"
assert_json '.ok and .data.confirmed' "$T/down-appT.json"
