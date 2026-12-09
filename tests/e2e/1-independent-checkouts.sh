#!/usr/bin/env bash
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
git config --global user.email a@b
git config --global user.name a
git config --global init.defaultBranch main
for b in pybase obs; do
  cp -r "$EX/bundles/$b" "$SRV/$b"
  cd "$SRV/$b" || exit 1
  git init -q && git add -A && git commit -qm v1 && git tag v1
done
mkapp() {
  cp -r "$EX/app" "$W/$1"
  cd "$W/$1" || exit 1
  rm -f stack.lock
  git init -q
  edit "s|path:../bundles/pybase|git+file://$SRV/pybase?ref=v1|; s|path:../bundles/obs|git+file://$SRV/obs?ref=v1|" stack.toml
  stack compile >/dev/null
  git add -A && git commit -qm init
}
mkapp appA
mkapp appB
echo 'Exact tool and service versions are locked'
cd "$W/appA" || exit 1
stack compile --locked --json >"$T/versions.json"
assert_json '.ok and all(.data.versions[]; .resolved != null and (.resolved | test("^[0-9]+(\\.[0-9]+)+$")))' "$T/versions.json"
assert_json '[.data.versions[] | select(.kind == "service")] | length == 2' "$T/versions.json"
for pair in $(jq -r '.data.versions[] | select(.kind == "service") | "\(.name)=\(.resolved)"' "$T/versions.json"); do
  svc=${pair%%=*}
  ver=${pair#*=}
  # A version 4 lock's [[service]] row: name, tool, requested, resolved.
  grep -A3 "^name = \"${svc}\"$" stack.lock | grep -qx "resolved = \"${ver}\"" || fail "service $svc is not locked at $ver"
done
echo 'Two independent checkouts start with distinct verified instances'
for a in appA appB; do
  cd "$W/$a" || exit 1
  stack up --json > "$T/up-$a.json"
  assert_json '.ok and (.data.checks | length == 2) and all(.data.checks[]; .ready and .identity == "instance" and .port >= 20000 and .port <= 29999)' "$T/up-$a.json"
  stack exec --require-all -- bash -c 'set -euo pipefail; uv sync -q; uv run pytest -q'
  # The declared task, without starting the services again.
  stack run test >"$T/run-$a.out" 2>&1 || { cat "$T/run-$a.out"; fail "stack run test failed in $a"; }
  if grep -q 'already running' "$T/run-$a.out"; then cat "$T/run-$a.out"; fail "stack run restarted services in $a"; fi
  # uv uses the locked interpreter on PATH, not a Python build it manages itself.
  py=$(stack exec -- python -c 'import sys; print(sys.executable)')
  uvpy=$(stack exec -- uv run --no-project python -c 'import sys; print(sys.executable)')
  [[ "$(stack exec -- uv run --no-project python -V)" == "$(stack exec -- python -V)" ]] || fail "uv ran $uvpy, not the locked $py"
  actual=$(stack exec --require postgres -- bash -c 'psql "$DATABASE_URL" -Atc "show data_directory"')
  expected=$(jq -r '.services.postgres.data_dir' "$W/$a/.stack/session.json")
  [[ "$actual" == "$expected" ]] || fail "wrong Postgres in $a"
  # The running servers are the locked releases, not whatever the request resolves to today.
  pg=$(stack exec --require postgres -- bash -c 'psql "$DATABASE_URL" -Atc "show server_version"')
  locked=$(jq -r '.data.versions[] | select(.name == "postgres") | .resolved' "$T/versions.json")
  [[ "$pg" == "$locked"* ]] || fail "Postgres $pg is not the locked $locked"
done
for s in postgres redis; do [[ "$(checked $s port "$T/up-appA.json")" != "$(checked $s port "$T/up-appB.json")" ]] || fail "$s port shared"; done
jq -se '.[0].services.postgres.data_dir != .[1].services.postgres.data_dir' "$W/appA/.stack/session.json" "$W/appB/.stack/session.json" >/dev/null
