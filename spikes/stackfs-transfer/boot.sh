#!/usr/bin/env bash
# Container entry point only. No published ports, inherited accounts or host keys.
set -euo pipefail
test -f /.dockerenv && test "$PWD" = /lab && test "$(id -u)" = 0 || exit 1
# Docker Desktop can also create inactive tunnel devices. Only lo may be up.
for flags in /sys/class/net/*/flags; do
  if (( $(cat "$flags") & 1 )); then test "$flags" = /sys/class/net/lo/flags; fi
done
test "$(wc -l < /proc/net/route)" -eq 1
tar -xf deps.tar
# No maintainer scripts, package daemons, generated system keys or /etc/ssh edits.
for pkg in ./*.deb; do
  dpkg-deb -x "$pkg" /lab/tools
done
ldconfig /lab/tools/usr/lib/*-linux-gnu
install -m 755 tools/usr/bin/{ssh,rsync} /usr/local/bin/
useradd --system --no-create-home --shell /usr/sbin/nologin sshd
useradd --create-home --password '*' --shell /bin/sh worker
useradd --create-home --shell /bin/sh sender
chmod 700 /home/{worker,sender}
install -d -m 755 /run/sshd
install -d -m 700 /run/lab-keys
chmod 755 /lab /lab/stack
chmod 644 /lab/*.py /lab/postgres.tar.gz

as_sender() {
  runuser -u sender -- env -i HOME=/home/sender PATH=/usr/local/bin:/usr/bin:/bin LC_ALL=C.UTF-8 \
    PYTHONDONTWRITEBYTECODE=1 "$@"
}
cd /home/sender
umask 077
ssh-keygen -q -t ed25519 -N '' -f /run/lab-keys/host
as_sender ssh-keygen -q -t ed25519 -N '' -f /home/sender/id
{ printf '[127.0.0.1]:2222 '; cat /run/lab-keys/host.pub; } > known_hosts
chown sender:sender known_hosts
{ printf 'restrict,from="127.0.0.1" '; cat id.pub; } > /home/worker/authorized_keys
chown worker:worker /home/worker/authorized_keys
as_sender test ! -r /home/worker/authorized_keys
runuser -u worker -- test ! -r /home/sender/id
cat > /run/lab-keys/config <<'CONFIG'
Port 2222
ListenAddress 127.0.0.1
HostKey /run/lab-keys/host
PidFile /run/lab-keys/sshd.pid
PermitRootLogin no
AllowUsers worker
AuthorizedKeysFile /home/worker/authorized_keys
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitTTY no
DisableForwarding yes
ForceCommand /usr/bin/python3 -B /lab/worker.py
CONFIG
/lab/tools/usr/sbin/sshd -D -e -f /run/lab-keys/config 2>/run/lab-keys/log &
daemon=$!
stop_sshd() {
  kill "$daemon" 2>/dev/null || true
  wait "$daemon" || true
}
trap stop_sshd EXIT
as_sender python3 -m unittest discover -s /lab -p test_spike.py >&2
if ! as_sender python3 /lab/bench.py "$1"; then
  tail -12 /run/lab-keys/log >&2
  exit 1
fi
stop_sshd
trap - EXIT
# Wait briefly for sshd's last child, then require no listeners in this namespace.
python3 - <<'PY'
import time
from pathlib import Path
for _ in range(100):
    if not any(row.split()[3] == '0A' for f in ('tcp', 'tcp6')
               for row in (Path('/proc/net') / f).read_text().splitlines()[1:]):
        break
    time.sleep(.02)
else:
    raise RuntimeError('TCP listener survived cleanup')
PY
echo 'Worker audited, no TCP listeners left.' >&2
