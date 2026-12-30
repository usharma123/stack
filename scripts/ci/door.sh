#!/usr/bin/env bash
# usage: scripts/ci/door.sh <the program stack>
#
# Tries docs/controller.md with a real sshd: that the key of an agent opens the door of a project and nothing else. The
# sshd belongs to this user and listens on a free port of 127.0.0.1, with keys made for it. It needs Linux with
# OpenSSH and python3, and no root. All it makes is in a directory that it removes.
set -euo pipefail
[ "$(uname -s)" = Linux ] || { echo "this needs Linux" >&2; exit 2; }
stack=$(realpath "$1")
sshd=$(PATH=$PATH:/usr/sbin command -v sshd) || { echo "there is no sshd: install openssh-server" >&2; exit 2; }
port=$(python3 -c 'import socket; print(socket.create_server(("127.0.0.1", 0)).getsockname()[1])')
dir=$(mktemp -d)
server=
trap '[ -z "$server" ] || kill "$server" 2>/dev/null || true; rm -rf "$dir"' EXIT
cd "$dir"
mkdir host bin
(cd host && env -u STACK_HOME "$stack" init)
ssh-keygen -q -t ed25519 -N '' -f hostkey
ssh-keygen -q -t ed25519 -N '' -f key
echo "restrict,command=\"STACK_HOME=$dir/host/.stack $stack door alice\" $(cat key.pub)" >keys
printf '%s\n' "ListenAddress 127.0.0.1" "Port $port" "HostKey $dir/hostkey" "PidFile none" "LogLevel VERBOSE" \
  "AuthorizedKeysFile $dir/keys" "StrictModes no" "UsePAM no" "PasswordAuthentication no" \
  "KbdInteractiveAuthentication no" "AcceptEnv STACK_*" "Subsystem sftp internal-sftp" >config
echo "[127.0.0.1]:$port $(cat hostkey.pub)" >known
printf '#!/bin/sh\nexec %s -F none -i %s -o IdentitiesOnly=yes -o UserKnownHostsFile=%s "$@"\n' \
  "$(command -v ssh)" "$dir/key" "$dir/known" >bin/ssh
chmod +x bin/ssh
"$sshd" -D -f "$dir/config" -E "$dir/log" &
server=$!
PATH=$dir/bin:$PATH
host=$(id -un)@127.0.0.1
export PATH STACK_HOME="ssh://$host:$port"

failed=0
expect() {
  local told
  told=$(timeout 10 "${@:3}" 2>&1 </dev/null || true)
  if [[ $told == *"$2"* ]]; then echo "ok      $1"; else printf 'FAILED  %s: %s\n' "$1" "$told"; failed=1; fi
}
doors() { grep -c "Starting session: forced-command" "$dir/log" || true; }
copy() { timeout 2 scp "${@:2}" -S "$dir/bin/ssh" -P "$port" known "$host:$dir/$1" >/dev/null 2>&1 </dev/null || true; }
door="a request is one line"
status='{"v":1,"op":"status","in":{}}'
for _ in $(seq 50); do "$stack" status >/dev/null 2>&1 && break; sleep 0.1; done
expect "a file is stored" "bytes:" "$stack" put known
expect "a shell is the door" "$door" ssh -p "$port" "$host"
expect "a command is the door" "$door" ssh -p "$port" "$host" "touch $dir/ran"
expect "sftp is the door" "$door" ssh -p "$port" -s "$host" sftp
before=$(doors)
copy new
copy old -O
expect "scp came to the door both times" "2 more" echo "$(($(doors) - before)) more"
for file in ran new old; do expect "nothing wrote the file $file" "No such file" ls "$file"; done
expect "there is no tunnel to the host" "prohibited" ssh -p "$port" -W "127.0.0.1:$port" "$host"
expect "there is no tunnel from the host" "forwarding failed" \
  ssh -p "$port" -o ExitOnForwardFailure=yes -N -R "0:127.0.0.1:$port" "$host"
expect "there is no terminal" "PTY allocation request failed" ssh -tt -p "$port" "$host"
expect "a variable that is sent names no other project" '"ok":true' \
  sh -c "echo '$status' | STACK_HOME=/ ssh -o 'SendEnv=STACK_*' -p $port $host"
cat key.pub >keys
expect "a key without the door is told apart" "command= is missing" "$stack" status
copy new
copy old -O
for file in new old; do expect "with that key scp writes the file $file in time" "ssh-ed25519" cat "$file"; done
: >keys
expect "a key that was taken away opens nothing" "Permission denied" "$stack" status
[ "$failed" = 0 ] || cat "$dir/log"
exit "$failed"
