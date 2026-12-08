#!/usr/bin/env bash
# Self-test of the no-mise gate (gate.sh): builds throwaway git repositories with planted cases
# and checks every mode's exit status and output. Needs bash, git and awk; no network.
#   verification/no-mise/self-test.sh
set -uo pipefail
export LC_ALL=C
here=$(cd "$(dirname "$0")" && pwd)
gate="$here/gate.sh" words="$here/words.txt"
root=$(mktemp -d "${TMPDIR:-/tmp}/gate-test.XXXXXX") || exit 2
trap 'rm -rf "$root"' EXIT
passed=0 failed=0
ok() { passed=$((passed + 1)); echo "ok   $1"; }
bad() { failed=$((failed + 1)); echo "FAIL $1"; [ -z "${2:-}" ] || printf '%s\n' "$2" | sed 's/^/     /'; }
TAB=$(printf '\t')

g() { git -C "$repo" -c user.name=gate-test -c user.email=gate-test@example.invalid "$@"; }
commit() { g add -A && g commit -qm "$1"; }
# run <want-exit> <args...>: the gate's output in $out, its exit status checked.
run() {
  local want=$1; shift
  out=$("$gate" -C "$repo" --words "$words" "$@" 2>&1); got=$?
  [ "$got" -eq "$want" ]
}
# check <name> <want-exit> <args...> then a here-doc of the expected output.
check() {
  local name=$1 want=$2; shift 2
  local expected; expected=$(cat)
  if ! run "$want" "$@"; then bad "$name: exit $got, wanted $want" "$out"
  elif [ "$out" != "$expected" ]; then bad "$name: output differs" "$(diff <(printf '%s\n' "$expected") <(printf '%s\n' "$out"))"
  else ok "$name"; fi
}
# contains <name> <want-exit> <regex> <args...>: exit status and one matching output line.
contains() {
  local name=$1 want=$2 regex=$3; shift 3
  if ! run "$want" "$@"; then bad "$name: exit $got, wanted $want" "$out"
  elif ! printf '%s\n' "$out" | grep -Eq -- "$regex"; then bad "$name: no line matches /$regex/" "$out"
  else ok "$name"; fi
}
allow() { printf '%s\n' "$@" | tr '|' '\t' >"$root/allow.tsv"; }

# ---- one repository with every kind of case ------------------------------------------------
repo="$root/repo"; git init -q "$repo"
mkdir -p "$repo/src" "$repo/docs" "$repo/tools/mise" "$repo/assets" "$repo/bin" "$repo/verification/no-mise"
echo 'call mise here' >"$repo/src/real.rs"                                   # real hit
echo 'a Promise and a premise; compromised.' >"$repo/src/words.rs"           # words only
printf 'the promise of mise\nPromiseLike FakeMise\n' >"$repo/src/mixed.rs"   # mixed lines
printf '  let f = ".mise-daemon-version";  \nmise_run();\n' >"$repo/src/compat.rs"  # allow-listed line, then not
echo 'provider-lock tracked_configs Skip_Deps' >"$repo/src/variants.rs"      # - and _ spellings
echo 'run mise' >"$repo/src/hidden.txt"                                      # hidden by -diff
echo 'src/hidden.txt -diff' >"$repo/.gitattributes"
echo 'ran mise install' >"$repo/docs/old.md"                                 # blob-pinned evidence
echo 'nothing here' >"$repo/tools/mise/run.txt"                              # path-only hit
printf 'x\000mise\000' >"$repo/assets/data.bin"                              # binary blob: scanned
printf '\000\000' >"$repo/assets/pitchfork.bin"                              # binary, path hit
ln -s /usr/local/bin/mise "$repo/bin/tool"                                   # symlink target
echo 'mise mise' >"$repo/verification/no-mise/own.txt"                       # the gate's own file
commit c1
c1=$(g rev-parse HEAD)
blob=$(g rev-parse HEAD:docs/old.md)
allow \
  'line|src/compat.rs|let f = ".mise-daemon-version";|kept marker' \
  "blob|docs/old.md|$blob|historical evidence" \
  'file|verification/no-mise/own.txt|-|the gate' \
  'file|verification/no-mise|-|the gate directory' \
  'line|src/compat.rs|gone();|nothing has this line'

check 'list: undisposed occurrences and the stale entry, nothing else' 0 --list --allow "$root/allow.tsv" <<EOF
area${TAB}kind${TAB}path${TAB}line${TAB}token${TAB}text
assets/${TAB}path${TAB}assets/pitchfork.bin${TAB}-${TAB}pitchfork${TAB}assets/pitchfork.bin
tools/${TAB}path${TAB}tools/mise${TAB}-${TAB}mise${TAB}tools/mise
tools/${TAB}path${TAB}tools/mise/run.txt${TAB}-${TAB}mise${TAB}tools/mise/run.txt
assets/${TAB}content${TAB}assets/data.bin${TAB}1${TAB}mise${TAB}x?mise?
src/${TAB}content${TAB}src/compat.rs${TAB}2${TAB}mise${TAB}mise_run();
src/${TAB}content${TAB}src/hidden.txt${TAB}1${TAB}mise${TAB}run mise
src/${TAB}content${TAB}src/mixed.rs${TAB}1${TAB}mise${TAB}the promise of mise
src/${TAB}content${TAB}src/mixed.rs${TAB}2${TAB}mise${TAB}PromiseLike FakeMise
src/${TAB}content${TAB}src/real.rs${TAB}1${TAB}mise${TAB}call mise here
src/${TAB}content${TAB}src/variants.rs${TAB}1${TAB}provider-lock${TAB}provider-lock tracked_configs Skip_Deps
src/${TAB}content${TAB}src/variants.rs${TAB}1${TAB}tracked_configs${TAB}provider-lock tracked_configs Skip_Deps
src/${TAB}content${TAB}src/variants.rs${TAB}1${TAB}skip_deps${TAB}provider-lock tracked_configs Skip_Deps
bin/${TAB}content${TAB}bin/tool${TAB}1${TAB}mise${TAB}/usr/local/bin/mise
src/${TAB}stale${TAB}src/compat.rs${TAB}-${TAB}line${TAB}gone();
EOF
contains 'report: totals' 0 '^  24 occurrences: 5 ordinary words filtered, 6 allow-listed, 13 undisposed$' --allow "$root/allow.tsv"
contains 'report: grouped by area' 0 '^  src/ +0 +8 +5$' --allow "$root/allow.tsv"
contains 'report: names the stale entry' 0 'stale line entry for src/compat.rs \(gone\(\);\)' --allow "$root/allow.tsv"
contains 'enforce: fails on findings' 1 'no-mise gate failed' --enforce --allow "$root/allow.tsv"

# The same commit without the stale entry still fails enforce on the real hits.
allow \
  'line|src/compat.rs|let f = ".mise-daemon-version";|kept marker' \
  "blob|docs/old.md|$blob|historical evidence" \
  'file|verification/no-mise/own.txt|-|the gate' \
  'file|verification/no-mise|-|the gate directory'
contains 'enforce: real hits alone fail' 1 '13 undisposed' --enforce --allow "$root/allow.tsv"

# ---- an edit to a blob-pinned file ---------------------------------------------------------
echo 'and again' >>"$repo/docs/old.md"; commit c2
contains 'blob: an edited file is a changed entry' 1 "changed blob entry for docs/old.md \\($blob\\)" --enforce --allow "$root/allow.tsv"
if run 0 --list --allow "$root/allow.tsv" && printf '%s\n' "$out" | grep -q "^docs/${TAB}content${TAB}docs/old.md${TAB}1${TAB}mise${TAB}"; then
  ok 'blob: the edited file'"'"'s occurrences are findings again'
else bad 'blob: edited file occurrences' "$out"; fi
contains 'commit argument: the pinned blob still matches at c1' 0 '^  24 occurrences: 5 ordinary words filtered, 6 allow-listed, 13 undisposed$' --allow "$root/allow.tsv" "$c1"

# ---- a clean commit passes enforce ---------------------------------------------------------
g rm -q src/real.rs src/mixed.rs src/variants.rs src/hidden.txt tools/mise/run.txt assets/pitchfork.bin bin/tool
printf '  let f = ".mise-daemon-version";  \n' >"$repo/src/compat.rs"
commit c3
c3=$(g rev-parse HEAD)
allow \
  'line|src/compat.rs|let f = ".mise-daemon-version";|kept marker' \
  "blob|docs/old.md|$(g rev-parse HEAD:docs/old.md)|historical evidence" \
  "blob|assets/data.bin|$(g rev-parse HEAD:assets/data.bin)|a binary blob is allow-listed by its blob ID" \
  'file|verification/no-mise/own.txt|-|the gate' \
  'file|verification/no-mise|-|the gate directory'
contains 'enforce: a fully disposed commit passes (binary blob allow-listed)' 0 '^no-mise gate passed$' --enforce --allow "$root/allow.tsv"
check 'list: nothing to list' 0 --list --allow "$root/allow.tsv" <<EOF
area${TAB}kind${TAB}path${TAB}line${TAB}token${TAB}text
EOF
echo 'mise' >"$repo/src/uncommitted.rs"
contains 'the commit is scanned, not the working tree' 0 '^no-mise gate passed$' --enforce --allow "$root/allow.tsv"
rm "$repo/src/uncommitted.rs"
contains 'a file entry for a removed file is stale' 1 'stale file entry for verification/no-mise/gone.txt' \
  --enforce --allow <(cat "$root/allow.tsv"; printf 'file\tverification/no-mise/gone.txt\t-\tthe gate\n')

# ---- a line entry covers one source line ---------------------------------------------------
printf '  let f = ".mise-daemon-version";  \nlet f = ".mise-daemon-version";\n' >"$repo/src/compat.rs"
commit two-lines
contains 'line entry: two matching lines are ambiguous' 1 'ambiguous line entry for src/compat.rs \(let f = ".mise-daemon-version";\)' --enforce --allow "$root/allow.tsv"
if run 0 --list --allow "$root/allow.tsv" && printf '%s\n' "$out" | grep -qx "src/${TAB}ambiguous${TAB}src/compat.rs${TAB}-${TAB}line${TAB}let f = \".mise-daemon-version\";"; then
  ok 'line entry: the ambiguous entry is listed'
else bad 'line entry: ambiguous entry not listed' "$out"; fi
g reset -q --hard "$c3"

# ---- many distinct tokens: the report drains its pipes -------------------------------------
awk 'BEGIN { for (i = 1; i <= 8000; i++) print "mise" i }' >"$repo/src/many.txt"
commit many
contains 'report: thousands of distinct tokens do not end it early' 0 '^    1 mise1006$' --allow "$root/allow.tsv"
contains 'enforce: thousands of distinct tokens exit 1, not 141' 1 'no-mise gate failed' --enforce --allow "$root/allow.tsv"
g reset -q --hard "$c3"

# ---- a line holding a NUL never matches a line entry ---------------------------------------
printf 'read mise\000\n' >"$repo/src/nul.rs"
printf 'read mise\n' >"$repo/src/text.rs"
commit nul
check 'NUL: a line with a NUL is a finding, and its line entry is stale' 0 --list --allow <(cat "$root/allow.tsv"
  printf 'line\tsrc/nul.rs\tread mise\twould hide a binary line\nline\tsrc/text.rs\tread mise\ta text line\n') <<EOF
area${TAB}kind${TAB}path${TAB}line${TAB}token${TAB}text
src/${TAB}content${TAB}src/nul.rs${TAB}1${TAB}mise${TAB}read mise?
src/${TAB}stale${TAB}src/nul.rs${TAB}-${TAB}line${TAB}read mise
EOF
g reset -q --hard "$c3"

# ---- flag names that are English phrases count only as whole words -------------------------
printf 'assert_no_timings shows_skip_deps\n--no-timings no_timings Skip-Deps is_mr_boxington\n' >"$repo/src/flags.rs"
commit flags
if run 0 --list --allow "$root/allow.tsv" && [ "$(printf '%s\n' "$out" | cut -f3-5 | grep '^src/flags.rs' | tr '\n' ' ')" = "src/flags.rs${TAB}2${TAB}no-timings src/flags.rs${TAB}2${TAB}no_timings src/flags.rs${TAB}2${TAB}skip-deps src/flags.rs${TAB}2${TAB}mr_boxington " ]; then
  ok 'bounded: --no-timings, no_timings, Skip-Deps and is_mr_boxington count; assert_no_timings does not'
else bad 'bounded flag names' "$out"; fi
g reset -q --hard "$c3"

# ---- whole-word names at the start and end of a line, and as a whole path name --------------
mkdir -p "$repo/flags"
printf 'skip_deps = true\nx = --no-timings\nno_timings\n' >"$repo/flags/no_timings"
commit edges
check 'bounded: a match at column one, at end of line and as a path name counts' 0 --list --allow "$root/allow.tsv" <<EOF
area${TAB}kind${TAB}path${TAB}line${TAB}token${TAB}text
flags/${TAB}path${TAB}flags/no_timings${TAB}-${TAB}no_timings${TAB}flags/no_timings
flags/${TAB}content${TAB}flags/no_timings${TAB}1${TAB}skip_deps${TAB}skip_deps = true
flags/${TAB}content${TAB}flags/no_timings${TAB}2${TAB}no-timings${TAB}x = --no-timings
flags/${TAB}content${TAB}flags/no_timings${TAB}3${TAB}no_timings${TAB}no_timings
EOF
contains 'bounded: such a file fails enforce' 1 '4 undisposed' --enforce --allow "$root/allow.tsv"
g reset -q --hard "$c3"

# ---- directories are scanned too -----------------------------------------------------------
repo="$root/emptytree"; git init -q "$repo"
empty=$(g hash-object -t tree -w /dev/null)
tree=$(printf '040000 tree %s\tmise\n' "$empty" | g mktree)
g update-ref HEAD "$(echo 'empty mise' | g commit-tree "$tree")"
check 'an empty directory named mise is a path finding' 0 --list --allow <(printf '# empty\n') <<EOF
area${TAB}kind${TAB}path${TAB}line${TAB}token${TAB}text
(root)${TAB}path${TAB}mise${TAB}-${TAB}mise${TAB}mise
EOF
contains 'an empty directory named mise fails enforce' 1 'no-mise gate failed' --enforce --allow <(printf '# empty\n')
tree=$(printf '040000 tree %s\ta\nb\000' "$empty" | g mktree -z)
g update-ref HEAD "$(echo 'newline dir' | g commit-tree "$tree")"
contains 'a directory name with a newline is refused' 2 'control character .*: a\?b' --allow <(printf '# empty\n')
repo="$root/repo"

# ---- trees the gate cannot represent: exit 2 -----------------------------------------------
# refused <name> <regex>: a fresh repository, set up by the commands on stdin, is refused.
refused() {
  local name=$1 regex=$2
  repo="$root/r-$passed-$failed"; git init -q "$repo"
  echo 'plain' >"$repo/ok.txt"; g add -A
  ( cd "$repo" && sh -e ) || { bad "$name: setup failed"; return; }
  g commit -qm refused
  contains "$name" 2 "$regex" --allow <(printf '# empty\n')
  rm -rf "$repo"
}
# The heredocs below are run by sh inside the repository and stage what they make.
refused 'a path with a newline is refused' 'control character .*: a\?b' <<'EOF'
touch "$(printf 'a\nb')" && git add -A
EOF
refused 'a path with a tab is refused' 'control character .*: a\?b' <<'EOF'
touch "$(printf 'a\tb')" && git add -A
EOF
refused 'a symlink target with a newline is refused' 'symlink target has a control character: link' <<'EOF'
ln -s "$(printf 'x\nmise')" link && git add -A
EOF
refused 'a submodule is refused' 'submodule cannot be scanned: sub' <<'EOF'
git update-index --add --cacheinfo 160000,0123456789012345678901234567890123456789,sub
EOF
repo="$root/repo"

# ---- malformed data files: exit 2 in every mode --------------------------------------------
for mode in --report --enforce --list; do
  contains "malformed ($mode): an entry without a reason" 2 'has no reason' $mode --allow <(printf 'line\tsrc/compat.rs\tx\t\n')
done
contains 'malformed: a file entry outside the gate' 2 'only for the gate and the tripwire' --allow <(printf 'file\tsrc/compat.rs\t-\twhy\n')
contains 'malformed: an abbreviated blob ID' 2 'needs a full blob ID' --allow <(printf 'blob\tdocs/old.md\tabc123\twhy\n')
contains 'malformed: an unknown kind' 2 'unknown entry kind glob' --allow <(printf 'glob\tsrc/*\t-\twhy\n')
contains 'malformed: a control character in a key' 2 'control character in its key' --allow <(printf 'line\tsrc/compat.rs\ta\001b\twhy\n')
contains 'malformed: three fields' 2 'four tab-separated fields' --allow <(printf 'line\tsrc/compat.rs\tx\n')
contains 'malformed: a word that cannot match' 2 'does not match the pattern' --allow "$root/allow.tsv" --words <(printf 'banana\n')
contains 'malformed: not a commit' 2 'not a commit' --allow "$root/allow.tsv" no-such-ref

echo "$passed passed, $failed failed"
[ "$failed" -eq 0 ]
