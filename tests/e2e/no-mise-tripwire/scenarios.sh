#!/usr/bin/env bash
# The tripwire's scenarios, one per row of scenarios.tsv. harness.sh runs each as
#   bash scenarios.sh <id>
# from $TRIPWIRE_PROJECT (an empty directory), with `stack` (the binary under test), the failing
# `mise` and `pitchfork` sentinels and the system directories on PATH, and fresh HOME, TMPDIR and
# STACK_{STATE,DATA,CACHE}_DIR: the store starts empty, so every release a scenario uses is
# downloaded from where stack.lock pins it (the network). A scenario fails (exit 1) when Stack
# does not do what the row says; harness.sh fails it (exit 3) when Stack ran mise or Pitchfork or
# left one of their files behind. Every scenario that starts services stops them on exit,
# however it ends. Runs under bash 3.2 (macOS) and needs git, jq, curl and perl from the system
# directories.
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
[ $# -eq 1 ] || { echo "usage: scenarios.sh <id>" >&2; exit 2; }
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
id=$1
: "${TRIPWIRE_PROJECT:?run me through harness.sh}" "${STACK_DATA_DIR:?run me through harness.sh}"
out="$TRIPWIRE_WORK/out"
mkdir -p "$out"
export GIT_CONFIG_GLOBAL="$HOME/.gitconfig" GIT_CONFIG_NOSYSTEM=1
git config --global user.email tripwire@example.invalid
git config --global user.name tripwire
git config --global init.defaultBranch main

fail() { echo "FAIL ($id): $*" >&2; exit 1; }
step() { echo "--- $id: $*"; }
# ok NAME ARGS...: `stack --json ARGS...` must succeed with "ok": true; its output is $out/NAME.json.
ok() {
  local name=$1 status=0
  shift
  stack --json "$@" >"$out/$name.json" 2>"$out/$name.err" || status=$?
  if [ "$status" -ne 0 ] || ! jq -e '.ok == true' "$out/$name.json" >/dev/null 2>&1; then
    cat "$out/$name.json" "$out/$name.err" >&2 || true
    fail "stack $* exited $status"
  fi
}
# refused CODE NAME ARGS...: `stack --json ARGS...` must fail with the error code CODE.
refused() {
  local code=$1 name=$2
  shift 2
  if stack --json "$@" >"$out/$name.json" 2>"$out/$name.err"; then
    cat "$out/$name.json" >&2
    fail "stack $* succeeded; expected $code"
  fi
  jq -e --arg c "$code" '.ok == false and .error.code == $c' "$out/$name.json" >/dev/null \
    || { cat "$out/$name.json" "$out/$name.err" >&2; fail "stack $* did not fail with $code"; }
}
# expect FILTER NAME: the jq FILTER holds for $out/NAME.json.
expect() { jq -e "$1" "$out/$2.json" >/dev/null || { cat "$out/$2.json" >&2; fail "$2: expected $1"; }; }
field() { jq -r --arg s "$1" --arg f "$2" '.data.checks[] | select(.service == $s) | .[$f]' "$out/$3.json"; }
accepting() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }
# in_store PATH: PATH lies in Stack's store.
in_store() { case "$1" in "$STACK_DATA_DIR"/store/*) return 0 ;; *) return 1 ;; esac; }

# Checkouts with services up; `down` runs in each on exit, however the scenario ends.
started=()
# shellcheck disable=SC2329 # run by the EXIT trap
stop_all() {
  local status=$? dir
  for dir in ${started[@]+"${started[@]}"}; do
    stack -C "$dir" --json down >"$out/exit-down.json" 2>&1 || { cat "$out/exit-down.json" >&2; status=1; }
  done
  exit "$status"
}
trap stop_all EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# up NAME [DIR]: `stack up` in DIR (default the project), recorded for the exit's `down`. Every
# service must be ready, and verified as its own instance (Postgres and Redis) or, for presets
# Stack cannot ask over the wire, by the preset's readiness check (`liveness`): $IDENTITY.
IDENTITY=instance
up() {
  local name=$1 dir=${2:-$PWD}
  started+=("$dir")
  (cd "$dir" && ok "$name" up --timeout 10m)
  expect "all(.data.checks[]; .ready and .identity == \"$IDENTITY\")" "$name"
}
# down NAME [DIR]: `stack down`, confirmed, with every process up NAME recorded gone and its
# port closed.
down() {
  local name=$1 dir=${2:-$PWD} pid port
  (cd "$dir" && ok "down-$name" down)
  expect '.data.confirmed == true' "down-$name"
  for pid in $(jq -r '.data.checks[].pid' "$out/$name.json"); do
    if kill -0 "$pid" 2>/dev/null; then fail "process $pid survived down"; fi
  done
  for port in $(jq -r '.data.checks[].port' "$out/$name.json"); do
    if accepting "$port"; then fail "port $port still accepts after down"; fi
  done
}
# project MANIFEST: write stack.toml in a new repository here, compile it and commit both.
project() {
  printf '%s\n' "$1" >stack.toml
  git init -q
  ok compile-project compile
  git add -A
  git commit -qm init
}

POSTGRES='[services.postgres]
preset = "postgres"
version = "17"'
REDIS='[services.redis]
preset = "redis"
version = "8"'

scenario_compile_install() {
  step 'examples/app (python, uv and jq tools, postgres and redis services) from an empty store'
  cp -R "$repo/examples/app" app
  cp -R "$repo/examples/bundles" bundles
  cd app
  rm -f stack.lock
  git init -q
  ok compile compile
  [ -f stack.lock ] || fail "compile wrote no stack.lock"
  expect '[.data.versions[] | select(.kind == "service")] | length == 2' compile
  git add -A
  git commit -qm init
  ok compile-locked compile --locked
  git diff --exit-code --quiet || fail "compile --locked changed committed files"
  ok doctor-cold doctor
  expect '[.data[] | select(.name == "store" and .ok and (.detail | contains("not installed")))] | length == 5' doctor-cold
  # The store holds at most its own lock and staging directories before install.
  [ -z "$(find "$STACK_DATA_DIR/store" -mindepth 1 -maxdepth 1 ! -name locks ! -name tmp 2>/dev/null)" ] \
    || fail "compile or doctor installed something: $(ls "$STACK_DATA_DIR/store")"
  ok install install
  ok doctor-warm doctor
  expect '[.data[] | select(.name == "store" and .ok and (.detail | contains("manifest")))] | length == 5' doctor-warm
  git diff --exit-code --quiet || fail "install or doctor changed committed files"
  [ -z "$(git status --porcelain --untracked-files=all)" ] || fail "install or doctor left files in the checkout: $(git status --porcelain)"
  for tool in python uv jq postgres valkey; do
    [ -d "$STACK_DATA_DIR/store/$tool" ] || fail "$tool is not in the store"
  done
  step 'every locked tool runs from the store'
  for tool in python uv jq psql valkey-server; do
    found=$(stack exec -- sh -c "command -v $tool")
    in_store "$found" || fail "$tool is $found, not in the store"
  done
  ok install-again install
  expect '.data.steps[] | select(.step == "install") | .detail.installed == []' install-again
}

scenario_rust_release() {
  step 'format, lint and run a stripped build with the installed Rust toolchain'
  project '[tools]
rust = "1.93.1"'
  mkdir src
  cat >Cargo.toml <<'TOML'
[package]
name = "smoke"
version = "0.1.0"
edition = "2021"

[profile.release]
strip = "symbols"
TOML
  printf '%s\n' 'fn main() {' '    println!("ready");' '}' >src/main.rs
  ok install install
  ok root exec -- rustc --print sysroot
  local rust tool
  rust=$(jq -r .data.stdout "$out/root.json")
  in_store "$rust" || fail "rustc outside the store: $rust"
  for tool in cargo cargo-fmt rustfmt cargo-clippy clippy-driver; do
    [ -x "$rust/bin/$tool" ] || fail "toolchain has no $tool"
  done
  ok fmt exec -- cargo fmt --check
  ok lint exec -- cargo clippy --offline --all-targets -- -D warnings
  ok build exec -- env RUSTFLAGS=-Dwarnings cargo build --offline --release
  expect '(.data.stderr | test("warning:|libLLVM") | not)' build
  ok run exec -- ./target/release/smoke
  expect '.data.stdout == "ready\n"' run
}

scenario_preset_postgres() {
  project "$POSTGRES"
  up up
  step 'a query over DATABASE_URL'
  [ "$(stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -X -Atc "select 40 + 2"')" = 42 ] || fail "the query did not return 42"
  in_store "$(stack exec -- sh -c 'command -v postgres')" || fail "postgres is not the store's"
  down up
}

scenario_preset_redis() {
  project "$REDIS"
  up up
  step 'PING over REDIS_URL'
  [ "$(stack exec --require redis -- sh -c 'redis-cli -u "$REDIS_URL" ping')" = PONG ] || fail "PING did not answer PONG"
  in_store "$(stack exec -- sh -c 'command -v valkey-server')" || fail "valkey-server is not the store's"
  down up
}

scenario_preset_cockroachdb() {
  project '[services.crdb]
preset = "cockroachdb"'
  IDENTITY=liveness
  up up
  step 'a query over COCKROACH_URL'
  answer=$(stack exec --require crdb -- sh -c 'cockroach sql --url "$COCKROACH_URL" --format=csv -e "select 40 + 2 as answer"')
  printf '%s\n' "$answer" | grep -qx 42 || fail "the query returned: $answer"
  down up
}

# http NAME VARIABLE PATH: GET http://127.0.0.1:$VARIABLE<PATH> succeeds from inside `stack exec`.
http_ok() {
  stack exec --require "$1" -- sh -c "curl -fsS --max-time 10 \"http://127.0.0.1:\$$2$3\"" >"$out/http.out" \
    || fail "GET :\$$2$3 failed: $(cat "$out/http.out")"
}

scenario_preset_nats() {
  project '[services.nats]
preset = "nats"'
  IDENTITY=liveness
  up up
  step 'the monitoring endpoint answers'
  http_ok nats NATS_MONITOR_PORT /healthz
  down up
}

scenario_preset_spicedb() {
  project '[services.authz]
preset = "spicedb"'
  IDENTITY=liveness
  up up
  step 'the HTTP health endpoint answers'
  http_ok authz SPICEDB_HTTP_PORT /healthz
  down up
}

TOOLS='[tools]
jq = "1.8.2"

[tasks.probe]
run = "command -v jq && jq -n \"40 + 2\""'

# The jq the task found, then 42.
check_probe() {
  local text=$1
  in_store "$(printf '%s\n' "$text" | sed -n 1p)" || fail "the task ran jq from $(printf '%s\n' "$text" | sed -n 1p), not the store"
  [ "$(printf '%s\n' "$text" | sed -n 2p)" = 42 ] || fail "the task printed: $text"
}

scenario_exec_run_cli() {
  project "$TOOLS"
  ok install install
  step 'stack exec finds the store jq'
  in_store "$(stack exec -- sh -c 'command -v jq')" || fail "exec did not find the store's jq"
  ok exec exec -- jq -n '40 + 2'
  expect '.data.exit_code == 0 and (.data.stdout | rtrimstr("\n")) == "42"' exec
  step 'stack run runs the task with it'
  check_probe "$(stack run probe)"
  ok run run probe
  expect '.data.exit_code == 0' run
  check_probe "$(jq -r .data.stdout "$out/run.json")"
}

# mcp NAME LINE...: each LINE (a JSON-RPC request) after the initialization, to `stack mcp`;
# the responses are $out/NAME.json, one per line.
mcp() {
  local name=$1
  shift
  {
    echo '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"tripwire","version":"0"}}}'
    echo '{"jsonrpc":"2.0","method":"notifications/initialized"}'
    printf '%s\n' "$@"
  } | stack mcp >"$out/$name.json" 2>"$out/$name.err" || { cat "$out/$name.err" >&2; fail "stack mcp exited non-zero"; }
}
# call ID TOOL JQ-ARGS...: a tools/call request for TOOL, its arguments the object `jq -n JQ-ARGS`
# builds with $dir set to the project directory. (Built by jq, not quoted by hand: bash 3.2
# keeps the backslashes of \" inside "$(...)".)
call() {
  local id=$1 tool=$2 args
  shift 2
  args=$(jq -cn --arg dir "$PWD" "$@") || fail "bad MCP arguments: $*"
  jq -cn --argjson id "$id" --arg tool "$tool" --argjson args "$args" \
    '{jsonrpc: "2.0", id: $id, method: "tools/call", params: {name: $tool, arguments: $args}}'
}
reply() { jq -c --argjson id "$1" 'select(.id == $id) | .result.structuredContent' "$out/$2.json"; }

scenario_exec_run_mcp() {
  project "$TOOLS"
  mcp mcp "$(call 1 stack_install '{dir: $dir}')" \
    "$(call 2 stack_exec --arg c "command -v jq && jq -n '40 + 2'" '{dir: $dir, command: ["sh", "-c", $c]}')" \
    "$(call 3 stack_run '{dir: $dir, task: "probe"}')"
  for n in 1 2 3; do
    reply "$n" mcp | jq -e '.ok == true' >/dev/null || { cat "$out/mcp.json" >&2; fail "MCP call $n failed"; }
  done
  check_probe "$(reply 2 mcp | jq -r .data.stdout)"
  check_probe "$(reply 3 mcp | jq -r .data.stdout)"
}

scenario_secrets_fnox() {
  project '[tools]
fnox = "1.39.0"

[tasks.deploy]
run = "printf \"key=%s\\n\" \"$DEPLOY_KEY\""
secrets = ["DEPLOY_KEY"]'
  cat >fnox.toml <<'TOML'
[providers.plain]
type = "plain"

[secrets]
DEPLOY_KEY = { provider = "plain", value = "fake-deploy-key-0001" }
OTHER_KEY = { provider = "plain", value = "fake-other-key-0002" }
TOML
  git add -A
  git commit -qm fnox
  ok install install
  in_store "$(stack exec -- sh -c 'command -v fnox')" || fail "fnox is not the store's"
  step 'doctor uses the installed fnox without exposing secret values'
  ok doctor doctor
  expect 'any(.data[]; .name == "fnox" and .ok and (.detail | contains(env.STACK_DATA_DIR + "/store/fnox/")))' doctor
  if grep -Eq 'fake-(deploy|other)-key-' "$out/doctor.json" "$out/doctor.err"; then fail "doctor printed a secret value"; fi
  step 'a task is granted its secret, and only it'
  [ "$(stack run deploy)" = key=fake-deploy-key-0001 ] || fail "stack run deploy did not get DEPLOY_KEY"
  [ -z "$(stack exec --secret DEPLOY_KEY -- sh -c 'printf "%s" "${OTHER_KEY:-}"')" ] || fail "an ungranted secret was injected"
  step 'granted values are redacted from captured output, CLI and MCP'
  ok exec exec --secret DEPLOY_KEY -- sh -c 'printf "%s\n" "$DEPLOY_KEY"'
  expect '.data.exit_code == 0 and (.data.stdout | contains("fake-deploy-key-0001") | not)' exec
  ok run run deploy
  expect '(.data.stdout | contains("fake-deploy-key-0001") | not)' run
  mcp mcp "$(call 1 stack_exec --arg c 'printf %s "$DEPLOY_KEY" | wc -c; printf %s "$DEPLOY_KEY"' '{dir: $dir, secrets: ["DEPLOY_KEY"], command: ["sh", "-c", $c]}')" \
    "$(call 2 stack_run '{dir: $dir, task: "deploy"}')"
  for n in 1 2; do
    reply "$n" mcp | jq -e '.ok == true and (.data.stdout | contains("fake-deploy-key-0001") | not)' >/dev/null \
      || { cat "$out/mcp.json" >&2; fail "MCP call $n failed or leaked the value"; }
  done
  # The command did see the value: its length, which is not redacted, is the value's.
  [ "$(reply 1 mcp | jq -r '.data.stdout | split("\n")[0] | gsub(" "; "")')" = 20 ] || fail "the MCP command was not granted DEPLOY_KEY"
  if grep -rq fake-deploy-key-0001 .stack "$STACK_STATE_DIR" 2>/dev/null; then fail "a granted value was written to disk"; fi
}

scenario_skills() {
  project '[tools]
fnox = "1.39.0"
jq = "1.8.2"

[skills]
dir = ".agents/skills"'
  ok install install
  step 'discovery reads the store, and links what the pinned releases ship'
  ok inspect inspect
  expect '(.data.skills | type) == "array" and all(.data.skills[]; .status != "unavailable")' inspect
  ok compile compile
  shipped=$(jq '[.data.skills[] | .skills // [] | .[]] | length' "$out/inspect.json")
  if [ "$shipped" -eq 0 ]; then
    # No release in the catalog ships a skill tree yet (fnox's is to come from stack-binaries):
    # discovery must say so without failing, and link nothing.
    [ -z "$(find .agents/skills -type l 2>/dev/null)" ] || fail "links were made with no skill shipped"
    refused skill_not_found skill skill fnox
  else
    for link in .agents/skills/*; do
      [ -L "$link" ] || continue
      in_store "$(cd "$link" && pwd -P)" || fail "$link does not point into the store"
    done
  fi
}

scenario_restart() {
  project "$POSTGRES"
  up up
  stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -X -q -v ON_ERROR_STOP=1 -c "create table kept (v int); insert into kept values (42)"'
  step 'restart gives a new server process over the same data'
  ok restart restart postgres
  expect '(.data.checks | length) == 1 and .data.checks[0].ready and .data.checks[0].identity == "instance"' restart
  [ "$(field postgres pid restart)" != "$(field postgres pid up)" ] || fail "restart kept the same process"
  [ "$(stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -X -Atc "select v from kept"')" = 42 ] || fail "the data did not survive restart"
  cp "$out/restart.json" "$out/up.json"
  down up
}

scenario_snapshot_restore() {
  project "$POSTGRES"
  up up
  q() { stack exec --require postgres -- sh -c "psql \"\$DATABASE_URL\" -X -q -At -v ON_ERROR_STOP=1 -c \"$1\""; }
  q 'create table t (v int); insert into t values (1)'
  step 'save, change, restore'
  ok save snapshot save one
  q 'insert into t values (2)'
  [ "$(q 'select count(*) from t')" = 2 ] || fail "the second row was not written"
  ok restore snapshot restore one
  [ "$(q 'select count(*) || chr(32) || max(v) from t')" = '1 1' ] || fail "restore did not bring back the saved data"
  ok list snapshot list
  expect '[.data.snapshots[]? // .data[]? | .name? // empty] | index("one") != null' list
  ok status status
  jq '{data: {checks: .data.checks}}' "$out/status.json" >"$out/up.json"
  down up
}

scenario_down() {
  project "$POSTGRES
$REDIS"
  up up
  step 'down stops both, ports closed, no process left'
  down up
  status=0
  stack --json status >"$out/status.json" 2>/dev/null || status=$?
  expect '.data.session == null and .data.healthy == false' status
  # Nothing run from the store outlives down.
  # pgrep -f matches its pattern as a regular expression; the store's path holds no metacharacter
  # a mktemp name or these directory names could add but `.`, which matches itself too.
  if pgrep -f "$STACK_DATA_DIR/store/" >/dev/null; then fail "a process from the store survived down: $(pgrep -fl "$STACK_DATA_DIR/store/")"; fi
  started=()
}

scenario_digest_refusal() {
  project '[tools]
jq = "1.8.2"'
  step 'a lock whose digest does not match the download is refused, and nothing is installed'
  cp stack.lock "$out/stack.lock.good"
  perl -pi -e 's/sha256 = "[0-9a-f]{64}"/sha256 = "'"$(printf '0%.0s' $(seq 64))"'"/g' stack.lock
  ! cmp -s stack.lock "$out/stack.lock.good" || fail "the lock holds no sha256 to corrupt"
  refused artifact_mismatch install-bad install
  # The store may keep the release's lock file, never an entry.
  [ -z "$(find "$STACK_DATA_DIR/store/jq" -mindepth 2 ! -name '.lock-*' 2>/dev/null)" ] \
    || fail "a refused download was installed: $(find "$STACK_DATA_DIR/store/jq")"
  refused artifact_mismatch exec-bad exec --install -- jq --version
  cp "$out/stack.lock.good" stack.lock
  ok install install
  step 'doctor and install catch a same-size change even with the store entry sealed'
  entry=$(cd "$(dirname "$(stack exec -- sh -c 'command -v jq')")" && pwd -P)
  in_store "$entry" || fail "jq is outside this scenario's store: $entry"
  ok doctor-clean doctor
  [ -f "$entry/jq" ] && [ ! -L "$entry/jq" ] || fail "jq is not a regular file"
  chmod u+w "$entry/jq"
  # ELF and Mach-O both start with a nonzero byte. Leave the size and mode intact.
  printf '\0' | dd of="$entry/jq" bs=1 count=1 conv=notrunc 2>/dev/null
  chmod u-w "$entry/jq"
  refused doctor_failed doctor-tampered doctor
  expect 'any(.error.details[]; .name == "store" and .ok == false and (.detail | contains("jq was changed")))' doctor-tampered
  refused artifact_mismatch install-tampered install
  step 'exec refuses an unsealed entry before running the command'
  chmod u+w "$entry"
  refused artifact_mismatch exec-tampered exec -- sh -c 'echo ran >"$TRIPWIRE_WORK/ran"'
  [ ! -e "$TRIPWIRE_WORK/ran" ] || fail "the command ran over a tampered store entry"
}

scenario_concurrent_worktrees() {
  mkdir repo
  cd repo
  project "$POSTGRES
$REDIS"
  git worktree add -q ../second
  step 'two worktrees install and start at once'
  ( ok up-one up --timeout 10m ) & one=$!
  ( cd ../second && ok up-two up --timeout 10m ) & two=$!
  started+=("$PWD" "$(cd ../second && pwd)")
  wait "$one" || fail "up in the first worktree failed"
  wait "$two" || fail "up in the second worktree failed"
  for n in one two; do expect 'all(.data.checks[]; .ready and .identity == "instance")' "up-$n"; done
  for s in postgres redis; do
    [ "$(field $s port up-one)" != "$(field $s port up-two)" ] || fail "the worktrees share $s's port"
  done
  a=$(stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -X -Atc "show data_directory"')
  b=$(cd ../second && stack exec --require postgres -- sh -c 'psql "$DATABASE_URL" -X -Atc "show data_directory"')
  [ "$a" != "$b" ] || fail "the worktrees share a Postgres data directory"
  step 'one store extraction per release'
  for tool in postgres valkey; do
    n=$(find "$STACK_DATA_DIR/store/$tool" -mindepth 2 -maxdepth 2 -type d | wc -l | tr -d ' ')
    [ "$n" = 1 ] || fail "$tool was extracted $n times"
  done
  down up-one
  down up-two ../second
  started=()
}

case "$id" in
  compile-install|rust-release|preset-postgres|preset-redis|preset-cockroachdb|preset-nats|preset-spicedb|exec-run-cli|exec-run-mcp|secrets-fnox|skills|restart|snapshot-restore|down|digest-refusal|concurrent-worktrees)
    "scenario_$(printf '%s' "$id" | tr - _)"
    echo "--- $id: passed" ;;
  *) echo "scenarios.sh: no scenario $id" >&2; exit 2 ;;
esac
