#!/usr/bin/env bash
set -u
[ $# -ge 3 ] || { echo "usage: $0 <stack version> <checkout> <command> [args...]" >&2; exit 2; }
for tool in node npm python3; do
  command -v "$tool" >/dev/null || { echo "$tool is required" >&2; exit 2; }
done
version=$1 checkout=$2
shift 2
grace=10 
iso=$(mktemp -d /tmp/stack-iso.XXXXXX) || exit 1
echo "isolated root: $iso" >&2
mkdir "$iso/steps" || exit 1
interrupt='' late='' signalled='' phase=setup n=0
keep() { echo "$1; keeping $iso" >&2; exit "${interrupt:-${2:-1}}"; }

on_signal() {
  echo "interrupted by SIG$1" >&2
  interrupt=${interrupt:-$2} signalled=1
  [ "$phase" != cleanup ] || late=1
  echo "$1" >>"$iso/steps/$n.cancel"
}
trap 'on_signal INT 130' INT
trap 'on_signal TERM 143' TERM
trap 'on_signal HUP 129' HUP

owner='
import os, signal, subprocess, sys, time
prefix, grace, cwd, argv = sys.argv[1], float(sys.argv[2]), sys.argv[3], sys.argv[4:]
script = os.getppid()
os.setsid()
group = os.getpgrp()

def requests():
    try:
        with open(prefix + ".cancel") as f:
            return f.read().split()
    except FileNotFoundError:
        return []

def finish(code, sweep):
    with open(prefix + ".status", "w") as f:
        f.write("%d\n" % code)
    if sweep:
        os.killpg(group, signal.SIGKILL)
    sys.exit(0)

if requests():
    finish(128 + getattr(signal, "SIG" + requests()[0]), False)
for s in (signal.SIGINT, signal.SIGQUIT):
    signal.signal(s, signal.SIG_DFL)  # bash starts background jobs with these ignored
try:
    step = subprocess.Popen(argv, cwd=cwd, close_fds=False)
except OSError as e:
    print("%s: %s" % (argv[0], e.strerror), file=sys.stderr)
    finish(127 if isinstance(e, FileNotFoundError) else 126, False)
for s in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT):
    signal.signal(s, signal.SIG_IGN)  # the owner acts on requests, not signals
sent, kill_at = 0, None
while step.poll() is None:
    asked = requests() or (["TERM"] if os.getppid() != script else [])  # the script died
    if asked and not sent:
        os.killpg(group, getattr(signal, "SIG" + asked[0]))
        kill_at = time.monotonic() + grace
    if len(asked) > 1:
        kill_at = time.monotonic()
    sent = len(asked)
    if kill_at is not None and time.monotonic() >= kill_at:
        finish(128 + signal.SIGKILL, True)
    time.sleep(0.05)
finish(step.returncode if step.returncode >= 0 else 128 - step.returncode, sent > 0)
'
step() {
  n=$((n + 1))
  if [ -n "$interrupt" ]; then
    case $phase in
      setup) keep "interrupted; nothing started" ;;
      run) return "$interrupt" ;;
      cleanup) [ -z "$late" ] || keep "cleanup was interrupted" ;;
    esac
  fi
  python3 -I -c "$owner" "$iso/steps/$n" "$grace" "$@" <&0 &
  local pid=$!
  until signalled=; wait "$pid" 2>/dev/null; [ -z "$signalled" ]; do :; done
  return "$(cat "$iso/steps/$n.status" 2>/dev/null || echo 1)"
}

global_receipt() {
  node -e '
    const fs = require("fs"), { createHash } = require("crypto");
    for (const f of process.argv.slice(1)) {
      let data;
      try { data = fs.readFileSync(f); } catch (e) {
        if (e.code !== "ENOENT") throw e;
        console.log(`absent ${f}`);
        continue;
      }
      console.log(`${createHash("sha256").update(data).digest("hex")}  ${f}`);
    }' ~/.config/pitchfork/config.toml ~/.local/state/pitchfork/state.toml ~/.config/mise/config.toml
}
global_receipt >"$iso/global-before" || keep "cannot read a global provider file"

for v in $(compgen -e); do
  case $v in MISE_*|__MISE*|PITCHFORK_*|STACK_*|npm_config_*|NPM_CONFIG_*) unset "$v" ;; esac
done
export STACK_STATE_DIR=$iso/stack/state STACK_DATA_DIR=$iso/stack/data STACK_CACHE_DIR=$iso/stack/cache
export MISE_DATA_DIR=$iso/mise/data MISE_CACHE_DIR=$iso/mise/cache MISE_STATE_DIR=$iso/mise/state \
  MISE_CONFIG_DIR=$iso/mise/config MISE_GLOBAL_CONFIG_FILE=$iso/mise/config/config.toml
export PITCHFORK_CONFIG_DIR=$iso/pf/config PITCHFORK_STATE_DIR=$iso/pf/state PITCHFORK_LOGS_DIR=$iso/pf/logs
export XDG_CONFIG_HOME=$iso/xdg/config XDG_DATA_HOME=$iso/xdg/data XDG_CACHE_HOME=$iso/xdg/cache \
  XDG_STATE_HOME=$iso/xdg/state UV_CACHE_DIR=$iso/uv-cache
export npm_config_cache=$iso/npm/cache npm_config_userconfig=$iso/npm/npmrc \
  npm_config_globalconfig=$iso/npm/global-npmrc npm_config_prefix=$iso/npm/prefix

step "$iso" npm install --prefix "$iso/cli" --save-exact "@ushawarma/stack@$version" || keep "npm install failed"
export PATH="$iso/cli/node_modules/.bin:$PATH"
step "$iso" stack setup || keep "stack setup failed"
{ step "$checkout" stack doctor && step "$checkout" stack compile; } || keep "doctor or compile failed; nothing started"
[ -z "$interrupt" ] || keep "interrupted; nothing started"

phase=run
step "$checkout" stack up --ttl 30m && step "$checkout" "$@"
status=$?

phase=cleanup
step "$checkout" stack down || keep "stack down failed; services may still run, see stack status"
if step "$checkout" stack exec -- sh -c 'command -v pitchfork >/dev/null'; then
  step "$checkout" stack exec -- pitchfork supervisor stop || keep "supervisor stop failed"
  step "$checkout" stack exec -- pitchfork supervisor status --json >"$iso/supervisor-after" ||
    keep "supervisor status failed"
  node -e 'process.exit(JSON.parse(require("fs").readFileSync(process.argv[1], "utf8")).status === "down" ? 0 : 1)' \
    "$iso/supervisor-after" || keep "the supervisor is not confirmed down"
fi
step "$checkout" stack gc || keep "stack gc failed"
[ -z "$late" ] || keep "cleanup was interrupted"
global_receipt >"$iso/global-after" || keep "cannot read a global provider file"
cmp -s "$iso/global-before" "$iso/global-after" || keep "a global provider file changed; the run was not isolated"
[ -z "$interrupt" ] || keep "interrupted; everything it started is stopped"
[ "$status" = 0 ] || keep "the command exited $status; everything it started is stopped" "$status"
rm -rf -- "$iso"
