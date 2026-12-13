#!/usr/bin/env bash
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
echo 'A custom service with an identity probe verifies as its own instance'
# Both checkouts use one copy of the bundle whose identity probe runs through a wrapper: in a
# checkout holding a `probe-port` file, the probe asks that port instead of the WEB_PORT Stack
# supplies. Only appG's first start uses the file, to verify a launch before its connection
# settings are shown to point at appF; every probe after that asks through Stack's environment.
bundle="$W/webid-probe-override"
cp -r "$EX/bundles/webid" "$bundle"
# Keep the example's handler and swap only the listener in this test's copy. Don't let
# importing it write __pycache__ into the locked path bundle.
cp "$E2E_HTTP" "$bundle/"
edit 's/^run = "exec python3 /run = "exec python3 -B /' "$bundle/bundle.toml"
edit 's/^http\.server\.ThreadingHTTPServer\(/from loopback_http import ThreadingHTTPServer\nThreadingHTTPServer(/' "$bundle/server.py"
grep -qxF 'from loopback_http import ThreadingHTTPServer' "$bundle/server.py" || fail "webid's server changed; update the loopback listener"
cat >"$bundle/probe-override.sh" <<'EOF'
# The probe runs in the checkout: prefer the port in its `probe-port` file, if any.
if [ -s probe-port ]; then WEB_PORT=$(cat probe-port); export WEB_PORT; fi
# Save a complete reply from the refused up. Its deadline can cut the last attempt short.
if [ -d observe ]; then
  "$@" >observe/pending || exit $?
  mv observe/pending observe/reply || exit 1
  exec cat observe/reply
fi
exec "$@"
EOF
probe='command = "python3 {{bundle_dir}}/probe.py"'
grep -qxF "$probe" "$bundle/bundle.toml" || fail "webid's identity probe is no longer '$probe'; update the wrapper"
edit 's|^command = "(python3 \{\{bundle_dir\}\}/probe\.py)"$|command = "sh {{bundle_dir}}/probe-override.sh $1"|' "$bundle/bundle.toml"
grep -qxF 'command = "sh {{bundle_dir}}/probe-override.sh python3 {{bundle_dir}}/probe.py"' "$bundle/bundle.toml" || fail "the identity probe was not wrapped"
for a in appF appG; do
  mkdir -p "$W/$a"
  printf '[[use]]\nbundle = "path:%s"\n' "$bundle" >"$W/$a/stack.toml"
done
cd "$W/appF" || exit 1
stack compile >/dev/null
stack up --json >"$T/up-appF.json"
assert_json '.ok and .data.checks[0].ready and .data.checks[0].identity == "instance"' "$T/up-appF.json"
f_token=$(stack exec --require web -- python3 -c 'import os,urllib.request; print(urllib.request.urlopen("http://127.0.0.1:%s/identity" % os.environ["WEB_PORT"]).read().decode())')
[[ "$f_token" == stack-* ]] || fail "appF's server answered '$f_token', not an instance token"
f_port=$(checked web port "$T/up-appF.json")

echo "A healthy server of another checkout cannot satisfy this checkout's probe"
cd "$W/appG" || exit 1
# The app's connection settings point at appF's (healthy, running) server.
printf '[env]\nWEB_PORT = "%s"\n' "$f_port" >>stack.toml
stack compile --json >"$T/compile-appG.json"
g_port=$(jq -r '.data.ports.web' "$T/compile-appG.json")
[[ "$g_port" =~ ^[0-9]+$ && "$g_port" != "$f_port" ]] || fail "appG's assigned port '$g_port' (appF's: $f_port)"
# Started and verified against its own server first, so the checks below compare one launch.
printf '%s\n' "$g_port" >probe-port
stack up --json >"$T/up-appG.json"
assert_json '.ok and .data.checks[0].ready and .data.checks[0].identity == "instance"' "$T/up-appG.json"
rm probe-port
# One probe each, with its full time, through the WEB_PORT Stack supplies: the exact answer,
# before `up` waits on it.
wrong="identity probe reached a different instance (reported '$f_token')"
# assert_wrong FILTER FILE: assert_json, with the expected reason as $wrong.
assert_wrong() { jq -e --arg wrong "$wrong" "$1" "$2" >/dev/null || fail "JSON assertion $1 in $2 (\$wrong: $wrong)"; }
if stack status --json >"$T/status-appG.json"; then fail "status called appG healthy against appF's server"; fi
assert_wrong '.ok and (.data.healthy | not) and (.data.checks[0] | .service == "web" and .ready == false and .reason_code == "wrong_instance" and .reason == $wrong)' "$T/status-appG.json"
expect_error service_unavailable stack exec --require web --json -- true
assert_wrong '.error.details[0].service == "web" and .error.details[0].reason == $wrong' "$T/expect-error.out"
# Both servers are already running. Allow a full 5 s probe and 3 s for the warm start.
# Require a reply from appF during this call, even if the last attempt timed out.
mkdir observe
if stack up --timeout 8s --json >"$T/up-appG-refused.json"; then fail "appG verified against appF's server"; fi
[[ -s observe/reply ]] || fail 'up never completed an identity probe'
mv observe/reply "$T/up-appG-identity.out"
mv observe "$T/up-appG-observed"
[[ $(cat "$T/up-appG-identity.out") == "$f_token" ]] || fail "up did not probe appF's server"
assert_json '.ok == false and .error.code == "timed_out" and .error.details[0].cause.code == "not_ready" and .error.details[0].cause.details[0].service == "web"' "$T/up-appG-refused.json"
if stack status --json >"$T/status-appG.json"; then fail "status called appG healthy after up was refused"; fi
assert_wrong '.data.checks[0] | .ready == false and .reason_code == "wrong_instance" and .reason == $wrong' "$T/status-appG.json"
stack down --json >"$T/down-appG.json"
assert_json '.ok and .data.confirmed' "$T/down-appG.json"
cd "$W/appF" || exit 1
stack status --json >"$T/status-appF.json"
assert_json '.ok and .data.checks[0].identity == "instance"' "$T/status-appF.json"
stack down --json >"$T/down-appF.json"
assert_json '.ok and .data.confirmed' "$T/down-appF.json"
# shellcheck disable=SC2046
assert_dead $(recorded_pids "$T/up-appF.json")
