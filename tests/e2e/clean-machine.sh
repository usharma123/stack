#!/usr/bin/env bash
# shellcheck disable=SC2016
set -Eeuo pipefail
[ $# -eq 1 ] || { echo "usage: $0 <path-to-stack-binary>" >&2; exit 2; }
binary="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
[ -x "$binary" ] || { echo "$binary is not executable" >&2; exit 2; }
for tool in git tar jq; do
  command -v "$tool" >/dev/null || { echo "$tool is not on PATH" >&2; exit 2; }
done
tripwire="$(cd "$(dirname "$0")" && pwd)/no-mise-tripwire"
seconds=${STACK_SMOKE_SECONDS:-900}
work=$(mktemp -d /tmp/ssmoke.XXXXXX)
work=$(cd "$work" && pwd -P)
home="$work/home" app="$work/app" out="$work/out" sysbin="$work/sysbin" standins="$work/standins"
mkdir -p "$home" "$app" "$out" "$sysbin" "$standins"
for tool in git tar; do ln -s "$(command -v "$tool")" "$sysbin/$tool"; done
clean_path="$standins:$sysbin:/usr/bin:/bin:/usr/sbin:/sbin"
standin_log="$work/standins.log"
: >"$standin_log"

fail() { echo "FAIL: $*" >&2; exit 1; }
step() { echo "--- $*"; }

retired=() walk=()
while read -r kind glob rest; do
  case "$kind" in name|path) ;; *) continue ;; esac
  [ -n "$glob" ] && [ -z "$rest" ] || fail "provider-files.txt: bad line: $kind $glob $rest"
  case "$kind:$glob" in name:*[.*]*) ;; name:*) retired+=("$glob") ;; esac
  [ ${#walk[@]} -eq 0 ] || walk+=(-o)
  walk+=("-$kind" "$glob")
done <"$tripwire/provider-files.txt"
[ ${#retired[@]} -gt 0 ] || fail "provider-files.txt names no program"

IFS=: read -r -a dirs <<<"${clean_path#"$standins":}"
for dir in "${dirs[@]}"; do
  for name in "${retired[@]}"; do
    if [ -e "$dir/$name" ] || [ -L "$dir/$name" ]; then
      fail "$dir/$name exists: this runner is not a clean machine"
    fi
  done
done
{
  printf '#!%s\n' "$(command -v bash)"
  printf "log='%s'\n" "$standin_log"
  sed '1d; /^log=/d' "$tripwire/sentinel.sh"
} >"$standins/standin"
chmod +x "$standins/standin"
for name in "${retired[@]}"; do ln -s standin "$standins/$name"; done

clean_env=(HOME="$home" PATH="$clean_path" USER="${USER:-runner}" LOGNAME="${LOGNAME:-runner}"
  TMPDIR="$work/tmp" LANG=C.UTF-8 GIT_CONFIG_GLOBAL="$home/.gitconfig" GIT_CONFIG_NOSYSTEM=1)
clean() { env -i "${clean_env[@]}" "$@"; }
mkdir -p "$work/tmp"

running() { jobs -r -p | grep -qx "$1"; }
group() { kill -0 -- "-$1" 2>/dev/null; }
stop() {
  local pid=$1 tenths=0
  kill -TERM -- "-$pid" 2>/dev/null || true
  if running "$pid"; then kill -TERM "$pid" 2>/dev/null || true; fi
  while { group "$pid" || running "$pid"; } && [ "$tenths" -lt 50 ]; do
    sleep 0.1
    tenths=$((tenths + 1))
  done
  if group "$pid"; then kill -KILL -- "-$pid" 2>/dev/null || true; fi
  if running "$pid"; then kill -KILL "$pid" 2>/dev/null || true; fi
  wait "$pid" 2>/dev/null || true
  tenths=0
  while group "$pid" && [ "$tenths" -lt 20 ]; do
    sleep 0.1
    tenths=$((tenths + 1))
  done
  if group "$pid"; then
    echo "process group $pid still has members after KILL" >&2
    return 1
  fi
}
set -m
sleep 30 >/dev/null 2>&1 &
probe=$!
set +m
if group "$probe"; then own_group=true; else own_group=false; fi
kill -KILL -- "-$probe" 2>/dev/null || kill -KILL "$probe" 2>/dev/null || true
wait "$probe" 2>/dev/null || true
[ "$own_group" = true ] || fail "bash $BASH_VERSION did not start a monitor-mode job in a process group of its own"
current=
stack() {
  local name=$1 tenths=0 status=0
  shift
  set -m
  (cd "$app" && exec env -i "${clean_env[@]}" "$binary" "$@") </dev/null >"$out/$name.out" 2>"$out/$name.err" &
  current=$!
  set +m
  while running "$current"; do
    if [ "$tenths" -ge $((seconds * 10)) ]; then
      stop "$current" || true
      current=
      echo "stack $*: still running after ${seconds}s, stopped" >&2
      tail -c 4000 "$out/$name.err" >&2 || true
      return 124
    fi
    sleep 0.1
    tenths=$((tenths + 1))
  done
  wait "$current" || status=$?
  current=
  return "$status"
}
ok() {
  local name=$1 status=0
  shift
  stack "$name" --json "$@" || status=$?
  if [ "$status" -ne 0 ] || ! jq -e '.ok == true' "$out/$name.out" >/dev/null 2>&1; then
    echo "stack --json $* exited $status:" >&2
    cat "$out/$name.out" >&2 || true
    tail -c 4000 "$out/$name.err" >&2 || true
    fail "stack $* did not succeed"
  fi
}
assert_json() { jq -e "$1" "$out/$2.out" >/dev/null || fail "$2: expected $1 in $(cat "$out/$2.out")"; }
accepting() { (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; }

up=false
cleanup() {
  local status=$?
  if [ -n "$current" ]; then
    stop "$current" || true
    current=
    status=1
  fi
  if [ "$up" = true ]; then
    stack cleanup-down --json down || status=1
  fi
  if [ -n "${STACK_SMOKE_EVIDENCE:-}" ]; then cp -R "$out/." "$STACK_SMOKE_EVIDENCE/" 2>/dev/null || true; fi
  if [ "$status" -eq 0 ]; then
    chmod -R u+w "$work" 2>/dev/null || true
    rm -rf "$work"
    echo "clean-machine smoke passed"
  else
    for log in "$out"/*.err; do
      [ -s "$log" ] || continue
      echo "=== $(basename "$log")" >&2
      tail -c 2000 "$log" >&2
    done
    echo "clean-machine smoke failed; work dir kept: $work" >&2
  fi
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

step "binary: $("$binary" --version) on $(uname -sm)"
step "none of ${retired[*]} is installed: each is a failing stand-in on Stack's PATH"
for name in "${retired[@]}"; do
  found=$(clean sh -c "command -v $name") || fail "the stand-in for $name is not on the clean PATH"
  [ "$found" = "$standins/$name" ] || fail "the clean PATH finds $name at $found"
done

step 'stack setup has nothing to install'
ok setup setup
assert_json '.data.installed == false' setup
[ -z "$(ls -A "$home")" ] || fail "setup wrote into HOME: $(ls -A "$home")"

step 'a project with postgres and redis, checked by doctor'
cat >"$app/stack.toml" <<'TOML'
[services.postgres]
preset = "postgres"
version = "17"

[services.redis]
preset = "redis"
version = "8"

[tasks.smoke]
run = "psql \"$DATABASE_URL\" -X -Atc 'select 40 + 2' && redis-cli -u \"$REDIS_URL\" ping"
services = ["postgres", "redis"]
TOML
(cd "$app" && clean git init -q -b main && clean git config user.email smoke@example.invalid && clean git config user.name smoke)
ok doctor doctor

step 'compile, then compile --locked from the committed lock'
ok compile compile
[ -f "$app/stack.lock" ] || fail "compile wrote no stack.lock"
assert_json '[.data.versions[] | select(.kind == "service") | .tool] | sort == ["postgres", "valkey"]' compile
(cd "$app" && clean git add -A && clean git commit -qm smoke)
ok compile-locked compile --locked
(cd "$app" && clean git diff --exit-code --quiet) || fail "compile --locked changed committed files"

step 'install puts PostgreSQL and Valkey in Stack'"'"'s own store'
ok install install
assert_json '.data as $d | ([$d.steps[] | select(.step == "install") | .detail.installed[]] | sort) == ([$d.versions[] | "\(.tool)@\(.resolved)"] | sort)' install
store="$home/.local/share/stack/store"
for tool in postgres valkey; do
  [ -d "$store/$tool" ] || fail "$tool is not in Stack's store ($store)"
done
(cd "$app" && clean git diff --exit-code --quiet) || fail "install changed committed files"

step 'up starts a verified Postgres and Redis'
up=true
ok up up --timeout 10m
assert_json '(.data.checks | map(.service) | sort) == ["postgres", "redis"] and all(.data.checks[]; .ready and .identity == "instance")' up
assert_json 'all(.data.checks[]; .pid | type == "number" and . == floor and . > 0)' up
pg_port=$(jq -r '.data.checks[] | select(.service == "postgres") | .port' "$out/up.out")
redis_port=$(jq -r '.data.checks[] | select(.service == "redis") | .port' "$out/up.out")
pids=$(jq -r '.data.checks[].pid' "$out/up.out")
for pid in $pids; do [[ $pid =~ ^[1-9][0-9]*$ ]] || fail "up reported a PID of $pid, not a positive integer"; done
accepting "$pg_port" || fail "nothing accepts on Postgres' port $pg_port"
accepting "$redis_port" || fail "nothing accepts on Redis' port $redis_port"

step 'exec reaches both endpoints, with the servers'"'"' clients from the store'
ok exec-query exec --require-all -- sh -c 'psql "$DATABASE_URL" -X -Atc "select 40 + 2"; redis-cli -u "$REDIS_URL" ping; printf "%s\n%s\n" "$DATABASE_URL" "$REDIS_URL"'
assert_json '.data.exit_code == 0' exec-query
query=$(jq -r .data.stdout "$out/exec-query.out")
[ "$(printf '%s\n' "$query" | sed -n 1p)" = 42 ] || fail "the query returned: $query"
[ "$(printf '%s\n' "$query" | sed -n 2p)" = PONG ] || fail "PING returned: $query"
case "$(printf '%s\n' "$query" | sed -n 3p)" in
  *":$pg_port/"*) ;;
  *) fail "DATABASE_URL does not name the verified port $pg_port: $query" ;;
esac
case "$(printf '%s\n' "$query" | sed -n 4p)" in
  *":$redis_port") ;;
  *) fail "REDIS_URL does not name the verified port $redis_port: $query" ;;
esac
ok exec-clients exec -- sh -c 'command -v psql; command -v redis-cli'
for client in $(jq -r .data.stdout "$out/exec-clients.out"); do
  case "$client" in "$store"/*) ;; *) fail "the command found $client, not a client from the store" ;; esac
done

step 'run runs the declared task against them'
stack run run smoke || { cat "$out/run.out" "$out/run.err" >&2; fail "stack run smoke failed"; }
[ "$(cat "$out/run.out")" = "42
PONG" ] || { cat "$out/run.out" "$out/run.err" >&2; fail "stack run smoke did not print 42 and PONG"; }

step 'down stops everything'
ok down down
assert_json '.data.confirmed == true' down
for pid in $pids; do
  if kill -0 "$pid" 2>/dev/null; then fail "service process $pid survived down"; fi
done
for port in "$pg_port" "$redis_port"; do
  if accepting "$port"; then fail "port $port still accepts after down"; fi
done
stack status --json status || true
assert_json '.data.session == null and .data.healthy == false' status
up=false

step "no ${retired[*]} ran, and none of their files is left"
if [ -s "$standin_log" ]; then
  sed 's/^/  /' "$standin_log" >&2
  fail "Stack ran a retired tool"
fi
found=$(find "$work" \( -path "$standins" -prune \) -o \( "${walk[@]}" \) -print) || fail "the walk of $work failed"
[ -z "$found" ] || fail "files of a retired tool were left: $found"
