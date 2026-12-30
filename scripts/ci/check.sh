#!/usr/bin/env bash
# usage: scripts/ci/check.sh <step>...
#
# Runs the named checks, all of them even after one fails, and ends with the result and the time of each.
# CI runs these same commands. Run scripts/ci/setup.sh with the same steps first.
#
#   workflows     actionlint and zizmor on .github, shellcheck on the scripts
#   dependencies  cargo-deny: licences, sources and versions of the crates
#   advisories    cargo-deny and uv audit against today's lists of known vulnerabilities
#   format        rustfmt, without changing a file
#   clippy        lints of all Rust code
#   rust          every Rust test
#   door          the door of a project behind a real sshd, only on Linux
#   python        ruff on the adapters and the examples and every Python test, on the oldest Python they support
#
# On Linux the Rust steps use the static musl target that is released.
set -euo pipefail
cd "$(dirname "$0")/../.."
PATH=$PWD/target/ci-tools/bin:$PATH
export UV_PYTHON=3.10
target=()
[ "$(uname -s)" != Linux ] || target=(--target "$(uname -m)-unknown-linux-musl")

run() {
  local status=0
  case "$1" in
    workflows)
      actionlint -pyflakes '' || status=1
      zizmor --offline --no-progress --quiet .github || status=1
      git ls-files -z 'scripts/*.sh' npm/bin/stack | xargs -0 shellcheck || status=1
      return "$status" ;;
    dependencies) cargo deny --locked check bans licenses sources ;;
    advisories)
      cargo deny --locked check advisories || status=1
      uv audit --locked --project adapters || status=1
      return "$status" ;;
    format) cargo fmt --check ;;
    clippy) cargo clippy --locked --all-targets ${target[@]+"${target[@]}"} -- -D warnings ;;
    rust) cargo nextest run --locked ${target[@]+"${target[@]}"} ;;
    door)
      cargo build --locked ${target[@]+"${target[@]}"} &&
        scripts/ci/door.sh "target/${target[1]:-}/debug/stack" ;;
    python)
      cd adapters
      uv run --locked ruff check . ../examples || status=1
      uv run --locked ruff format --check . ../examples || status=1
      uv run --locked pytest -n 4 || status=1
      cd ..
      return "$status" ;;
    *) echo "unknown step: $1" >&2; return 2 ;;
  esac
}

read -ra steps <<<"$*"
[ ${#steps[@]} -gt 0 ] || { sed -n '2,/^set/s/^# \{0,1\}//p' "$0"; exit 2; }
results=() failed=0
for step in "${steps[@]}"; do
  [ -z "${GITHUB_ACTIONS:-}" ] || echo "::group::$step"
  started=$SECONDS result=ok
  run "$step" || result=FAILED failed=1
  [ -z "${GITHUB_ACTIONS:-}" ] || echo "::endgroup::"
  results+=("$(printf '%-13s %-6s %4ds' "$step" "$result" $((SECONDS - started)))")
done
printf '%s\n' "${results[@]}"
exit "$failed"
