#!/bin/bash
set -euo pipefail
export PGDATA=$FLEET/data/$SLOT PGHOST=127.0.0.1 PGPORT=$((BASE_PORT + SLOT)) PGUSER=postgres
export DATABASE_URL=postgresql://postgres@127.0.0.1:$PGPORT/postgres
mkdir -p "$FLEET/data" "$FLEET/seeds"

start() {
    postgres -h "$PGHOST" -p "$PGPORT" -k '' >"$PGDATA.log" 2>&1 &
    pid=$!
    until grep -qs '^ready' "$PGDATA/postmaster.pid"; do
        kill -0 "$pid"
        sleep .005
    done
}

reset_db() {
    if [[ -f $PGDATA/postmaster.pid ]]; then pg_ctl stop -s -m fast; fi
    rm -rf "$PGDATA"
    cp -cR "$1" "$PGDATA"
    start
}

key=$(sha256sum migrations/*.sql migrate.sh | sha256sum | cut -d' ' -f1)
seed=$FLEET/seeds/$key
if [[ ${1-} == build ]]; then
    [[ ! -d $seed ]] || exit 0
    reset_db "$FLEET/empty"
    ./migrate.sh
    kill -INT "$pid"
    wait "$pid"
    building=$(mktemp -d "$FLEET/seeds/building.XXXXXX")
    cp -cR "$PGDATA/." "$building"
    mv "$building" "$seed"
    exit
fi
[[ -d $seed ]] || lockf -k "$seed.lock" "$0" build
if [[ ! -f $PGDATA/seed || $(<"$PGDATA/seed") != "$key" ]]; then
    reset_db "$seed"
    echo "$key" >"$PGDATA/seed"
elif ! pg_ctl status >/dev/null; then
    start
fi
exec ./test.sh
