#!/bin/bash
set -euo pipefail
[[ $SLOT =~ ^[0-9]+$ && $FLEET == /* && -d $FLEET/empty && -d $FLEET/data ]]
export PGDATA=$FLEET/data/$SLOT PGHOST=127.0.0.1 PGPORT=$((BASE_PORT + SLOT)) PGUSER=postgres
export DATABASE_URL=postgresql://postgres@127.0.0.1:$PGPORT/postgres
clone=$FLEET/clone
[[ -d $FLEET/seeds ]] || mkdir -p "$FLEET/seeds"
start() {
    postgres -h "$PGHOST" -p "$PGPORT" -k '' >"$PGDATA.log" 2>&1 &
    pid=$!
    until [[ -f $PGDATA/postmaster.pid && $(<"$PGDATA/postmaster.pid") == "$pid"$'\n'*$'\n'ready* ]]; do
        kill -0 "$pid"
        sleep .005
    done
}
reset_db() {
    if [[ -f $PGDATA/postmaster.pid ]]; then pg_ctl stop -s -m fast; fi
    if [[ -e $PGDATA ]]; then rm -rf "$PGDATA"; fi
    "$clone" "$1" "$PGDATA" || cp -cR "$1" "$PGDATA"
}
digest=$(sha256sum migrations/*.sql migrate.sh | sha256sum)
key=${digest%% *}
seed=$FLEET/seeds/$key
if [[ ${1-} == build ]]; then
    [[ ! -d $seed ]] || exit 0
    reset_db "$FLEET/empty"
    start
    trap 'kill -INT "$pid" 2>/dev/null || :; wait "$pid" || :' EXIT
    ./migrate.sh
    kill -INT "$pid"
    wait "$pid"
    trap - EXIT
    building=$(mktemp -d "$FLEET/seeds/building.XXXXXX")
    "$clone" "$PGDATA" "$building/copy" || cp -cR "$PGDATA" "$building/copy"
    mv "$building/copy" "$seed"
    rmdir "$building"
    echo "$key" >"$PGDATA/seed"
    exit 0
fi
[[ -d $seed ]] || lockf -k "$seed.lock" "$0" build
if [[ ! -f $PGDATA/seed || $(<"$PGDATA/seed") != "$key" ]]; then
    reset_db "$seed"
    echo "$key" >"$PGDATA/seed"
    start
elif [[ ! -f $PGDATA/postmaster.pid ]] || ! pg_ctl status >/dev/null; then
    start
fi
exec ./test.sh
