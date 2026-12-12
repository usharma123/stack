# shellcheck shell=bash
# Shared by the TLA+ verify skills under .cursor/skills/verify-stack-*/: source it, then call
# `verify_model <skill dir> <spec> [parallel config]` and `verify_rust <test>...` (or `verify_rust_list <file>`).
# Needs bash, Java 11+, git, curl, and sha256sum or shasum.
set -euo pipefail

VERIFY_ROOT=$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)
TLA_URL=${VERIFY_TLA_URL:-https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar}
TLA_SHA256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88
# VERIFY_TLA_URL and VERIFY_TLA_JAR move the download and the cached jar (tests/verification.test.mjs);
# the checksum is fixed.
TLA_JAR=${VERIFY_TLA_JAR:-"$VERIFY_ROOT/target/verification/tla2tools.jar"}

# Whether the file $1 has the pinned TLA+ v1.7.4 checksum.
tla_checksum_ok() {
  local actual
  if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "$1" | cut -d' ' -f1)
  else
    actual=$(shasum -a 256 "$1" | cut -d' ' -f1)
  fi
  [ "$actual" = "$TLA_SHA256" ]
}

# The TLA+ tools jar, downloaded on first use, and checked against the pinned checksum on every
# use, a cached copy included: a jar that does not match stops the run.
tla_jar() {
  mkdir -p "$(dirname "$TLA_JAR")"
  if [ ! -f "$TLA_JAR" ]; then
    local partial
    partial=$(mktemp "$TLA_JAR.XXXXXX")
    if ! curl --connect-timeout 10 --max-time 300 --retry 3 --retry-delay 5 --retry-max-time 900 -fsSL "$TLA_URL" -o "$partial"; then
      rm -f "$partial"
      echo "cannot download $TLA_URL" >&2
      return 1
    fi
    if ! tla_checksum_ok "$partial"; then
      rm -f "$partial"
      echo "downloaded tla2tools.jar does not match sha256 $TLA_SHA256" >&2
      return 1
    fi
    mv "$partial" "$TLA_JAR"
  fi
  if ! tla_checksum_ok "$TLA_JAR"; then
    echo "$TLA_JAR does not match sha256 $TLA_SHA256; delete it to download it again" >&2
    return 1
  fi
}

# A fresh evidence directory for the skill named $1, recording the source it checks.
verify_evidence() {
  mkdir -p "$VERIFY_ROOT/target/verification"
  EVIDENCE=$(mktemp -d "$VERIFY_ROOT/target/verification/$1.XXXXXX")
  {
    git -C "$VERIFY_ROOT" rev-parse HEAD
    git -C "$VERIFY_ROOT" status --porcelain
  } >"$EVIDENCE/source.log"
  printf 'Evidence: %s\n' "$EVIDENCE"
}

# Check the spec $2 in the skill directory $1 under every config `expected.tsv` lists. Compare
# the exit code, the violated invariant (or `-` for a pass) and the distinct states with the
# table. Every config file in the directory
# must be listed, and a table that lists none fails. The last row counts without a trailing
# newline, and TLC reads its standard input from /dev/null, never from the table. Every config
# runs even when an earlier one fails. Writes `<config>.log` and a `summary.tsv` to $EVIDENCE.
# VERIFY_SKIP_MODELS=1 checks no model (and needs no Java), for a run of the Rust tests alone.
# VERIFY_TLC_JOBS (default 1) limits workers across all JVMs. With two or more slots, $3 can
# name an exhaustive search to use two. A counterexample always gets one worker because its
# state count depends on which violation is found first. Parallel runs start the largest
# expected state count first and still report in table order. Each JVM then gets the serial
# collector and a heap of half the machine's memory divided by the slot count (verify_tlc_heap_mb).
verify_model() {
  if [ "${VERIFY_SKIP_MODELS:-0}" = 1 ]; then
    echo "Models skipped (VERIFY_SKIP_MODELS=1)"
    return 0
  fi
  local dir=$1 spec=$2 failed=0 checked=0 cfg exit invariant states
  local jobs=${VERIFY_TLC_JOBS:-1}
  case "$jobs" in ''|*[!0-9]*) echo "VERIFY_TLC_JOBS must be a positive integer, not '$jobs'" >&2; return 2 ;; esac
  jobs=$((10#$jobs)) # decimal, whatever its leading zeros
  [ "$jobs" -gt 0 ] || { echo "VERIFY_TLC_JOBS must be a positive integer, not '$VERIFY_TLC_JOBS'" >&2; return 2; }
  tla_jar
  for cfg in "$dir"/*.cfg; do
    if ! cut -f1 "$dir/expected.tsv" | grep -qx "$(basename "$cfg")"; then
      echo "$(basename "$cfg") is not listed in $dir/expected.tsv" >&2
      failed=1
    fi
  done
  # The table's rows, in order.
  local cfgs=() exits=() invariants=() counts=() workers=() n=0
  while IFS=$'\t' read -r cfg exit invariant states || [ -n "$cfg" ]; do
    case "$cfg" in ''|'#'*|config) continue ;; esac
    cfgs[n]=$cfg exits[n]=$exit invariants[n]=$invariant counts[n]=$states
    workers[n]=1
    if [ "$jobs" -gt 1 ] && [ "$cfg" = "${3:-}" ] && [ "$exit" = 0 ] && [ "$invariant" = - ]; then
      workers[n]=2
    fi
    n=$((n + 1))
  done <"$dir/expected.tsv"
  printf 'config\texit\tviolated\tdistinct_states\tverdict\n' >"$EVIDENCE/summary.tsv"
  local i statuses=() order=() next=0 reported=0 running=0 pid own_tmp='' java=(java -XX:+UseParallelGC)
  if [ "$jobs" -eq 1 ]; then
    for ((i = 0; i < n; i++)); do order+=("$i"); done
  else
    java=(java -XX:+UseSerialGC "-Xmx$(verify_tlc_heap_mb "$jobs")m")
    # TLC unpacks its standard modules (Naturals.tla, ...) into java.io.tmpdir; two starting at
    # once in one directory read each other's half-written files. Give each config its own.
    own_tmp=1
    # Largest expected state count first, so the longest configs do not start last.
    while IFS=$'\t' read -r _ i; do order+=("$i"); done < <(
      for ((i = 0; i < n; i++)); do printf '%s\t%s\n' "${counts[i]}" "$i"; done | sort -t$'\t' -k1,1nr -k2,2n)
    # Stop every TLC still running if this run fails or is interrupted. These replace the
    # caller's EXIT, INT and TERM traps and are cleared afterwards: no caller sets any.
    VERIFY_TLC_PIDS=()
    trap 'verify_tlc_stop' EXIT
    trap 'verify_tlc_stop; trap - EXIT; exit 130' INT
    trap 'verify_tlc_stop; trap - EXIT; exit 143' TERM
  fi
  local before_collect
  while [ "$reported" -lt "$n" ]; do
    # Start configs while there is room: one at a time in the foreground, as always, with one job.
    while [ "$next" -lt "$n" ]; do
      i=${order[next]}
      [ "$((running + workers[i]))" -le "$jobs" ] || break
      next=$((next + 1))
      if [ "$jobs" -eq 1 ]; then
        statuses[i]=0
        (verify_tlc_run "$dir" "$spec" "${cfgs[i]}" "${workers[i]}" "${java[@]}") || statuses[i]=$?
        break
      else
        verify_tlc_run "$dir" "$spec" "${cfgs[i]}" "${workers[i]}" "${java[@]}" &
        VERIFY_TLC_PIDS[i]=$!
        running=$((running + workers[i]))
      fi
    done
    # Collect the configs that have finished (no `wait -n` in bash 3.2).
    before_collect=$running
    for ((i = 0; i < n; i++)); do
      pid=${VERIFY_TLC_PIDS[i]-}
      if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
        statuses[i]=0
        wait "$pid" || statuses[i]=$?
        VERIFY_TLC_PIDS[i]=
        running=$((running - workers[i]))
      fi
    done
    # Report, in table order, every finished config up to the first still running.
    while [ "$reported" -lt "$n" ] && [ -n "${statuses[reported]-}" ]; do
      i=$reported
      reported=$((reported + 1))
      checked=$((checked + 1))
      verify_tlc_report "${cfgs[i]}" "${exits[i]}" "${invariants[i]}" "${counts[i]}" "${statuses[i]}" || failed=1
    done
    # A single free slot may not fit the next config. Try again immediately only on progress.
    if [ "$running" -gt 0 ] && [ "$running" -eq "$before_collect" ]; then
      sleep 1
    fi
  done
  if [ "$jobs" -gt 1 ]; then
    trap - EXIT INT TERM
  fi
  if [ "$checked" -eq 0 ]; then
    echo "$dir/expected.tsv lists no config" >&2
    failed=1
  fi
  return "$failed"
}

# Compare one finished config's log, and the TLC exit status $5, with its row of the table
# ($1 config, $2 exit, $3 invariant, $4 distinct states); append its row to summary.tsv and
# print it. Fails on a mismatch.
verify_tlc_report() {
  local cfg=$1 exit=$2 invariant=$3 states=$4 status=$5 log got_inv got_states verdict=ok
  log="$EVIDENCE/${cfg%.cfg}.log"
  got_inv=$(sed -n 's/^Error: Invariant \([A-Za-z0-9_]*\) is violated\.$/\1/p' "$log" | head -1)
  got_states=$(sed -n 's/^[0-9]* states generated, \([0-9]*\) distinct states found.*/\1/p' "$log" | tail -1)
  [ -n "$got_inv" ] || got_inv=-
  if [ "$status" != "$exit" ] || [ "$got_inv" != "$invariant" ] || [ "$got_states" != "$states" ]; then
    verdict=MISMATCH
  fi
  if [ "$invariant" = - ] && ! grep -q '^Model checking completed. No error has been found.$' "$log"; then
    verdict=MISMATCH
  fi
  # Checked here: the caller tests this function's status, which turns `set -e` off inside it.
  printf '%s\t%s\t%s\t%s\t%s\n' "$cfg" "$status" "$got_inv" "$got_states" "$verdict" >>"$EVIDENCE/summary.tsv" || return 1
  printf '%-44s exit %-3s %-34s %10s distinct states  %s\n' "$cfg" "$status" "$got_inv" "$got_states" "$verdict"
  if [ "$verdict" != ok ]; then
    echo "  expected exit $exit, $invariant, $states distinct states; see $log" >&2
    return 1
  fi
}

# The heap, in MiB, for each of $1 concurrent TLC JVMs: half the machine's memory shared
# between them, leaving the other half for each JVM's off-heap fingerprint set, metaspace and
# the OS (16 GB and 4 jobs: about 2 GiB each). At least 512; 1024 when the memory is unknown.
verify_tlc_heap_mb() {
  local total_kb=
  if [ -r /proc/meminfo ]; then
    total_kb=$(sed -n 's/^MemTotal: *\([0-9]*\) kB$/\1/p' /proc/meminfo)
  elif command -v sysctl >/dev/null 2>&1; then
    total_kb=$(sysctl -n hw.memsize 2>/dev/null) && total_kb=$((total_kb / 1024)) || total_kb=
  fi
  case "$total_kb" in ''|*[!0-9]*) echo 1024; return ;; esac
  local mb=$((total_kb / 1024 / 2 / $1))
  [ "$mb" -ge 512 ] || mb=512
  echo "$mb"
}

# Become TLC with $4 workers on the spec $2 in the directory $1 under the config $3, run by the
# java command $5..., writing `<config>.log` and `<config>.states` in $EVIDENCE. Call it in a
# subshell, `( … )` or `&`: it changes directory and replaces the shell, so a background
# config's PID is its JVM's.
verify_tlc_run() {
  local dir=$1 spec=$2 cfg=$3 count=$4 tmp=()
  shift 4
  if [ -n "${own_tmp-}" ]; then
    mkdir -p "$EVIDENCE/.tmp/${cfg%.cfg}" || return 1
    tmp=("-Djava.io.tmpdir=$EVIDENCE/.tmp/${cfg%.cfg}")
  fi
  cd "$dir" && exec "$@" ${tmp[@]+"${tmp[@]}"} -cp "$TLA_JAR" tlc2.TLC -workers "$count" -metadir "$EVIDENCE/${cfg%.cfg}.states" \
    -config "$cfg" "$spec" </dev/null >"$EVIDENCE/${cfg%.cfg}.log" 2>&1
}

# Stop the TLC processes verify_model started in the background, and wait for them.
verify_tlc_stop() {
  local pid
  for pid in "${VERIFY_TLC_PIDS[@]-}"; do [ -z "$pid" ] || kill "$pid" 2>/dev/null || true; done
  for pid in "${VERIFY_TLC_PIDS[@]-}"; do [ -z "$pid" ] || wait "$pid" 2>/dev/null || true; done
  VERIFY_TLC_PIDS=()
}

# Run the named Rust tests, each exactly, and require each to pass. A name is a library test
# (`module::tests::name`), an integration test as `tests/<crate>.rs <name>`, or a test of the
# `stack` binary itself as `src/main.rs <name>`; each target is built and run once. Set VERIFY_SKIP_RUST=1 to check only the models; CARGO overrides the
# command (e.g. CARGO="cargo +1.93.1"), and CARGO_BUILD_JOBS bounds the build as usual.
# VERIFY_TARGET_DIR moves cargo's target directory (default target/verification/build, apart from
# the usual target/ so a verification build never invalidates a developer's; CI points it at
# target/, the directory its build cache restores). Prints `Rust: <n> tests passed`.
verify_rust() {
  if [ "${VERIFY_SKIP_RUST:-0}" = 1 ]; then
    echo "Rust tests skipped (VERIFY_SKIP_RUST=1)"
    return 0
  fi
  local cargo test target targets=() names=() name entry
  read -r -a cargo <<<"${CARGO:-cargo}"
  : >"$EVIDENCE/rust.log"
  for entry in "$@"; do
    case "$entry" in
      "tests/"*" "*) target=${entry%% *}; target=${target#tests/}; target=${target%.rs} ;;
      "src/main.rs "*) target=bin ;;
      *) target=lib ;;
    esac
    case " ${targets[*]-} " in *" $target "*) ;; *) targets+=("$target") ;; esac
  done
  for target in "${targets[@]}"; do
    names=()
    for entry in "$@"; do
      case "$entry" in
        "tests/$target.rs "*) names+=("${entry#* }") ;;
        "tests/"*) ;;
        "src/main.rs "*) [ "$target" = bin ] && names+=("${entry#* }") ;;
        *) [ "$target" = lib ] && names+=("$entry") ;;
      esac
    done
    local select=(--lib)
    case "$target" in
      lib) ;;
      bin) select=(--bin stack) ;;
      *) select=(--test "$target") ;;
    esac
    (cd "$VERIFY_ROOT" && "${cargo[@]}" test --locked --target-dir "${VERIFY_TARGET_DIR:-$VERIFY_ROOT/target/verification/build}" "${select[@]}" -- --exact "${names[@]}") \
      >>"$EVIDENCE/rust.log" 2>&1 || { tail -40 "$EVIDENCE/rust.log" >&2; return 1; }
  done
  for entry in "$@"; do
    name=${entry#tests/* }
    name=${name#src/main.rs }
    grep -Fxq "test $name ... ok" "$EVIDENCE/rust.log" || { echo "Rust test $entry did not pass; see $EVIDENCE/rust.log" >&2; return 1; }
  done
  echo "Rust: $# tests passed (${targets[*]}; $EVIDENCE/rust.log)"
}

# verify_rust with the tests listed in the file $1, one per line (`#` comments and blank lines
# skipped, the last line counted without a trailing newline). A missing list, or one that names no
# test, fails.
verify_rust_list() {
  local tests=() test
  [ -f "$1" ] || { echo "no Rust test list $1" >&2; return 1; }
  while IFS= read -r test || [ -n "$test" ]; do
    case "$test" in ''|'#'*) ;; *) tests+=("$test") ;; esac
  done <"$1"
  [ ${#tests[@]} -gt 0 ] || { echo "$1 names no Rust test" >&2; return 1; }
  verify_rust "${tests[@]}"
}
