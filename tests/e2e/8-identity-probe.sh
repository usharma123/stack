#!/usr/bin/env bash
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
echo 'A custom service with an identity probe verifies as its own instance'
for a in appF appG; do
  mkdir -p "$W/$a"
  printf '[[use]]\nbundle = "path:%s"\n' "$EX/bundles/webid" >"$W/$a/stack.toml"
done
cd "$W/appF" || exit 1
stack compile >/dev/null
stack up --json >"$T/up-appF.json"
assert_json '.ok and .data.checks[0].ready and .data.checks[0].identity == "instance"' "$T/up-appF.json"
stack exec --require web -- python3 -c 'import os,urllib.request; urllib.request.urlopen("http://127.0.0.1:%s/identity" % os.environ["WEB_PORT"]).read()'
f_port=$(checked web port "$T/up-appF.json")

echo "A healthy server of another checkout cannot satisfy this checkout's probe"
cd "$W/appG" || exit 1
# The app's connection settings point at appF's (healthy, running) server.
printf '[env]\nWEB_PORT = "%s"\n' "$f_port" >>stack.toml
stack compile >/dev/null
# The probe keeps answering appF's token, so the wait for readiness can only run out. Without
# --timeout it runs out at Stack's 90 s readiness window, as `not_ready`; 15 s is the probe's own
# 5 s bound plus 10 s for the rest of `up` (environment, launch) on a slow runner, so at least
# one identity check completes first. Past --timeout the same `not_ready` is the cause of a
# `timed_out`. The deadline also caps a probe still running when it passes, which is then
# reported as not answering: either way the identity probe ran and did not verify this
# checkout's instance, unlike a plain timeout (not yet started, port closed, process gone).
if stack up --timeout 15s --json >"$T/up-appG.json"; then fail "appG verified against appF's server"; fi
assert_json '.ok == false and .error.code == "timed_out" and .error.details[0].cause.code == "not_ready" and .error.details[0].cause.details[0].service == "web" and (.error.details[0].cause.details[0].reason | test("^identity probe (reached a different instance|did not answer within)"))' "$T/up-appG.json"
expect_error service_unavailable stack exec --require web --json -- true
stack down --json >"$T/down-appG.json"
assert_json '.ok and .data.confirmed' "$T/down-appG.json"
cd "$W/appF" || exit 1
stack status --json >"$T/status-appF.json"
assert_json '.ok and .data.checks[0].identity == "instance"' "$T/status-appF.json"
stack down --json >"$T/down-appF.json"
assert_json '.ok and .data.confirmed' "$T/down-appF.json"
# shellcheck disable=SC2046
assert_dead $(recorded_pids "$T/up-appF.json")
