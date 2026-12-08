#!/usr/bin/env bash
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
echo 'A custom service with an identity probe verifies as its own instance'
# appG uses a copy of the bundle whose probe asks the port its app's connection settings name:
# WEB_PORT, or the port in $redirect once that file holds one. Writing the file points the app
# at another server without changing its configuration, so each command below checks the same
# verified launch.
redirect="$T/appG-web-port"
cp -r "$EX/bundles/webid" "$W/webid-redirect"
cat >"$W/webid-redirect/redirect.sh" <<EOF
if [ -s "$redirect" ]; then WEB_PORT=\$(cat "$redirect"); export WEB_PORT; fi
exec python3 "\$(dirname "\$0")/probe.py"
EOF
edit 's|^command = .*|command = "sh {{bundle_dir}}/redirect.sh"|' "$W/webid-redirect/bundle.toml"
mkdir -p "$W/appF" "$W/appG"
printf '[[use]]\nbundle = "path:%s"\n' "$EX/bundles/webid" >"$W/appF/stack.toml"
printf '[[use]]\nbundle = "path:%s"\n' "$W/webid-redirect" >"$W/appG/stack.toml"
cd "$W/appF" || exit 1
stack compile >/dev/null
stack up --json >"$T/up-appF.json"
assert_json '.ok and .data.checks[0].ready and .data.checks[0].identity == "instance"' "$T/up-appF.json"
f_token=$(stack exec --require web -- python3 -c 'import os,urllib.request; print(urllib.request.urlopen("http://127.0.0.1:%s/identity" % os.environ["WEB_PORT"]).read().decode())')
[[ "$f_token" == stack-* ]] || fail "appF's server answered '$f_token', not an instance token"
f_port=$(checked web port "$T/up-appF.json")

echo "A healthy server of another checkout cannot satisfy this checkout's probe"
cd "$W/appG" || exit 1
stack compile >/dev/null
stack up --json >"$T/up-appG.json"
assert_json '.ok and .data.checks[0].ready and .data.checks[0].identity == "instance"' "$T/up-appG.json"
# The app's connection settings now point at appF's (healthy, running) server.
printf '%s\n' "$f_port" >"$redirect"
# One probe each, with its full time: the exact answer, before `up` waits on it.
wrong="identity probe reached a different instance (reported '$f_token')"
# assert_wrong FILTER FILE: assert_json, with the expected reason as $wrong.
assert_wrong() { jq -e --arg wrong "$wrong" "$1" "$2" >/dev/null || fail "JSON assertion $1 in $2 (\$wrong: $wrong)"; }
if stack status --json >"$T/status-appG.json"; then fail "status called appG healthy against appF's server"; fi
assert_wrong '.ok and (.data.healthy | not) and (.data.checks[0] | .service == "web" and .ready == false and .reason_code == "wrong_instance" and .reason == $wrong)' "$T/status-appG.json"
expect_error service_unavailable stack exec --require web --json -- true
assert_wrong '.error.details[0].service == "web" and .error.details[0].reason == $wrong' "$T/expect-error.out"
# `up` refuses too. It keeps probing until its deadline (90 s by default); 30 s is room for the
# steps before verifying on a slow runner. A probe its deadline cuts short says it did not
# answer, so only the step and the service are asserted here; the answer is checked above, and
# again after, on the same launch.
if stack up --timeout 30s --json >"$T/up-appG-redirected.json"; then fail "appG verified against appF's server"; fi
assert_json '.ok == false and .error.code == "timed_out" and .error.details[0].cause.code == "not_ready" and .error.details[0].cause.details[0].service == "web"' "$T/up-appG-redirected.json"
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
