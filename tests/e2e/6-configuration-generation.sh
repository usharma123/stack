#!/usr/bin/env bash
# Variables in command strings are expanded by the child.
# shellcheck disable=SC2016
set -Eeuo pipefail
# shellcheck source=tests/e2e/assert.sh
source "${STACK_E2E_ASSERT:-/tmp/stack-e2e-assert.sh}"
# A checkout name no other scenario uses: copied into an existing directory, the app would land
# inside it and this scenario would compile that one's manifest instead.
app="$W/appGeneration"
[[ ! -e "$app" ]] || fail "$app already exists"
cp -r "$EX/app" "$app"
cd "$app" || exit 1
rm -f stack.lock
edit "s|path:../bundles/pybase|git+file://$SRV/pybase?ref=v1|; s|path:../bundles/obs|git+file://$SRV/obs?ref=v1|" stack.toml
# NATS, whose upstream publishes every minor release, moves from 2.10 to 2.11: a new locked
# release, so a new generation of the service configuration.
printf '\n[services.nats]\npreset = "nats"\nversion = "2.10"\n' >>stack.toml
nats_version() { stack exec --require nats -- bash -c 'curl -fsS "http://127.0.0.1:$NATS_MONITOR_PORT/varz"' | jq -r .version; }
stack compile --json >"$T/generation-compile.json"
jq -e --arg srv "$SRV" '[.data.bundles[] | {name, source}] == [{name: "pybase", source: "git+file://\($srv)/pybase?ref=v1"}, {name: "obs", source: "git+file://\($srv)/obs?ref=v1"}]' "$T/generation-compile.json" >/dev/null \
  || fail "the app does not use both v1 bundles: $(jq -c '[.data.bundles[] | {name, source, commit}]' "$T/generation-compile.json")"
# Each pin is the commit its v1 tag names, read from the bundle's own repository.
for bundle in pybase obs; do
  tagged=$(git -C "$SRV/$bundle" rev-parse 'v1^{commit}')
  jq -e --arg name "$bundle" --arg commit "$tagged" 'any(.data.bundles[]; .name == $name and .commit == $commit)' "$T/generation-compile.json" >/dev/null \
    || fail "$bundle is not pinned at its v1 commit $tagged: $(jq -c '[.data.bundles[] | {name, commit}]' "$T/generation-compile.json")"
done
stack up --json >"$T/old-generation.json"
old=$(nats_version)
[[ "$old" == 2.10.* ]] || fail "unexpected initial NATS: $old"
stack exec --require redis -- bash -c 'redis-cli -u "$REDIS_URL" set stack-generation preserved' >/dev/null
edit 's/version = "2.10"/version = "2.11"/' stack.toml
stack compile --json >"$T/generation-recompile.json"
# A project change moves the locked service version, never the bundle pins.
jq -se '(.[0].data.bundles | length == 2) and (.[0].data.bundles | map({source, commit, digest, content_hash})) == (.[1].data.bundles | map({source, commit, digest, content_hash}))' "$T/generation-compile.json" "$T/generation-recompile.json" >/dev/null || fail 'bundle pins changed for a project change'
jq -e '.data.versions[] | select(.name == "nats") | .requested == "2.11" and (.resolved | startswith("2.11.")) and (.moved_from | startswith("2.10."))' "$T/generation-recompile.json" >/dev/null || fail 'the changed NATS request was not re-resolved'
# The new release is installed (nothing starts), so only the stale generation stands in the way.
stack install --json >"$T/generation-install.json"
assert_json '.ok' "$T/generation-install.json"
if stack status --json >"$T/stale.json"; then fail 'stale service configuration was reported healthy'; fi
assert_json '.ok and .data.stale and all(.data.checks[]; .ready == false)' "$T/stale.json"
expect_error service_unavailable stack exec --require-all --json -- touch "$T/stale-executed"
[[ ! -e "$T/stale-executed" ]] || fail 'stale command was executed'
# up starts the new generation: the old server is replaced, never adopted as the new one.
stack up --json >"$T/new-generation.json"
assert_json '.ok and all(.data.checks[]; .ready)' "$T/new-generation.json"
jq -se '.[0].data.session.id != .[1].data.session.id' "$T/old-generation.json" "$T/new-generation.json" >/dev/null || fail 'the session was not renewed'
old_pid=$(checked nats pid "$T/old-generation.json")
if kill -0 "$old_pid" 2>/dev/null; then fail 'old NATS process survived the generation change'; fi
[[ "$old_pid" != "$(checked nats pid "$T/new-generation.json")" ]] || fail 'NATS was not replaced'
new=$(nats_version)
[[ "$new" == 2.11.* ]] || fail "the new generation runs NATS $new"
recovered=$(stack exec --require redis -- bash -c 'redis-cli -u "$REDIS_URL" get stack-generation')
[[ "$recovered" == preserved ]] || fail 'the generation change reset the Redis data'
stack status --json >"$T/current.json"
assert_json '.ok and (.data.stale == false) and all(.data.checks[]; .ready)' "$T/current.json"
stack down --json >"$T/down.json"
assert_json '.ok and .data.confirmed' "$T/down.json"
