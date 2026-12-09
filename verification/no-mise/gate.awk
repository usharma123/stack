# The scanner behind verification/no-mise/gate.sh (see README.md there). Run with LC_ALL=C and
#   -v PAT=<lower-case ERE> -v PREFIXLEN=<length of "<sha>:">
# over four inputs, each introduced by a `phase=` operand:
#   phase=words   words.txt           ordinary words a matched token may be (filtered)
#   phase=allow   allow.tsv           the allow-list (kind, path, key, reason)
#   phase=tree    git ls-tree -r      "<mode> <type> <blob>\t<path>": blob IDs and the path scan
#                                     (gate.sh has refused paths with control characters)
#   phase=content git grep -z -a, NULs as \001 (\001s as \002), plus symlink targets as line 1
#                                     "<sha>:<path>\001<line>\001<text>": the content scan
# and -v BOUND=<ERE>: the names that count only as whole words (see gate.sh).
# It prints tab-separated records for gate.sh to format:
#   U  area kind path line token text   an undisposed occurrence (kind: path or content)
#   E  area problem entry-kind path key where
#                                       an allow-list entry that is stale, changed or ambiguous
#   S  name count                        totals: occurrences, filtered, disposed, undisposed
# A malformed data file is reported on stderr and ends the run with status 2.

function trim(s) { sub(/^[ \t\r]+/, "", s); sub(/[ \t\r]+$/, "", s); return s }

function area(p) { return index(p, "/") ? substr(p, 1, index(p, "/")) : "(root)" }

function bad(msg) { print FILENAME ":" FNR ": " msg > "/dev/stderr"; malformed = 1 }

# Whether characters i and j (= i + 1) of t belong to one token: both letters or digits, and not
# a lower-case-to-upper-case step (camelCase), so `FakeMise` gives `Mise` and `PromiseLike`
# gives `Promise`. Underscores, dots, dashes and every other character end a token.
function joins(t, i, j,   a, b) {
  a = substr(t, i, 1); b = substr(t, j, 1)
  if (a !~ /[A-Za-z0-9]/ || b !~ /[A-Za-z0-9]/) return 0
  if (a ~ /[a-z0-9]/ && b ~ /[A-Z]/) return 0
  return 1
}

# Every token occurrence of PAT in text: each match, widened to the token around it.
function scan(kind, path, lineno, text,   lc, off, rest, s, e, n, m) {
  lc = tolower(text); n = length(text); off = 0; rest = lc
  while (match(rest, PAT)) {
    s = off + RSTART; e = s + RLENGTH - 1
    m = substr(lc, s, RLENGTH)
    # A whole-word name: nothing word-like before it (unless it starts the line) or after it
    # (unless it ends the line). substr(t, 0, 1) is t's first character, so guard both ends.
    if (m ~ ("^(" BOUND ")$") && ((s > 1 && substr(text, s - 1, 1) ~ /[A-Za-z0-9_]/) || (e < n && substr(text, e + 1, 1) ~ /[A-Za-z0-9_]/))) {
      off = e; rest = substr(lc, off + 1); continue
    }
    while (s > 1 && joins(text, s - 1, s)) s--
    while (e < n && joins(text, e, e + 1)) e++
    occurrence(kind, path, lineno, text, substr(lc, s, e - s + 1))
    off = e; rest = substr(lc, off + 1)
  }
}

function occurrence(kind, path, lineno, text, token,   id, key, t) {
  total++
  if (token in WORD) { filtered++; return }
  if (path in FILE_E) { used[FILE_E[path]] = 1; disposed++; return }
  if (path in BLOB_E) {
    id = BLOB_E[path]
    if (BLOB[path] == KEY[id]) { used[id] = 1; disposed++; return }
  } else if (kind == "content" && index(text, "\001") == 0) {
    key = path SUBSEP trim(text)
    if (key in LINE_E) {
      id = LINE_E[key]; used[id] = 1; disposed++
      # A line entry may cover one source line; a second matching line makes it ambiguous.
      if (!((id, lineno) in ON)) { ON[id, lineno] = 1; lines[id]++ }
      return
    }
  }
  undisposed++
  # Printable output: control characters (tabs, NULs of a binary blob, ...) as ?, and at most
  # 300 bytes of a line.
  t = text; gsub(/[\001-\037\177]/, "?", t)
  if (length(t) > 300) t = substr(t, 1, 300) "..."
  print "U\t" area(path) "\t" kind "\t" path "\t" lineno "\t" token "\t" t
}

phase == "words" {
  w = trim($0)
  if (w == "" || w ~ /^#/) next
  if (w !~ /^[a-z0-9]+$/) { bad("a word is lower-case letters and digits only: " w); next }
  if (w in WORD) { bad("duplicate word " w); next }
  if (!match(w, PAT)) { bad("word " w " does not match the pattern, so it filters nothing"); next }
  WORD[w] = 1
  next
}

phase == "allow" {
  if (trim($0) == "" || $0 ~ /^#/) next
  nf = split($0, f, "\t")
  if (nf != 4) { bad("an entry is four tab-separated fields: kind, path, key, reason"); next }
  k = f[1]; p = f[2]; key = trim(f[3]); r = trim(f[4])
  if (key ~ /[\001-\037\177]/) { bad("entry for " p " has a control character in its key"); next }
  if (r == "" || r == "-") { bad("entry for " p " has no reason"); next }
  if (p == "" || p ~ /^\// || p ~ /(^|\/)\.\.?(\/|$)/) { bad("bad path " p); next }
  entries++
  KIND[entries] = k; PATH[entries] = p; KEY[entries] = key; LINE[entries] = FILENAME ":" FNR
  if (k == "line") {
    if (key == "") { bad("line entry for " p " has no line text"); next }
    if ((p SUBSEP key) in LINE_E) { bad("duplicate line entry for " p); next }
    LINE_E[p SUBSEP key] = entries
  } else if (k == "blob") {
    if (key !~ /^[0-9a-f]+$/ || (length(key) != 40 && length(key) != 64)) { bad("blob entry for " p " needs a full blob ID"); next }
    if ((p in BLOB_E) || (p in FILE_E)) { bad("more than one blob or file entry for " p); next }
    BLOB_E[p] = entries
  } else if (k == "file") {
    # Only the gate's own files and the tripwire may be exempted whole, unpinned.
    if (p !~ /^verification\/no-mise(\/|$)/ && p !~ /^tests\/e2e\/no-mise-tripwire(\/|$)/) { bad("file entries are only for the gate and the tripwire: " p); next }
    if (key != "-") { bad("file entry for " p " takes - as its key"); next }
    if ((p in BLOB_E) || (p in FILE_E)) { bad("more than one blob or file entry for " p); next }
    FILE_E[p] = entries
  } else {
    bad("unknown entry kind " k " (line, blob or file)")
  }
  next
}

phase == "tree" {
  if (malformed) exit 2
  tab = index($0, "\t"); p = substr($0, tab + 1)
  split(substr($0, 1, tab - 1), m, " ")
  BLOB[p] = m[3]
  scan("path", p, "-", p)
  next
}

phase == "content" {
  rec = substr($0, PREFIXLEN + 1)
  t1 = index(rec, "\001"); p = substr(rec, 1, t1 - 1); rec = substr(rec, t1 + 1)
  t2 = index(rec, "\001"); scan("content", p, substr(rec, 1, t2 - 1), substr(rec, t2 + 1))
  next
}

END {
  if (malformed) exit 2
  for (i = 1; i <= entries; i++) {
    p = PATH[i]
    if (KIND[i] != "line" && !(p in BLOB)) problem = "stale"
    else if (KIND[i] == "blob" && BLOB[p] != KEY[i]) problem = "changed"
    else if (!(i in used)) problem = "stale"
    else if (KIND[i] == "line" && lines[i] > 1) problem = "ambiguous"
    else continue
    print "E\t" area(p) "\t" problem "\t" KIND[i] "\t" p "\t" KEY[i] "\t" LINE[i]
  }
  print "S\toccurrences\t" total + 0
  print "S\tfiltered\t" filtered + 0
  print "S\tdisposed\t" disposed + 0
  print "S\tundisposed\t" undisposed + 0
}
