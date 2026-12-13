#!/usr/bin/env bash
set -euo pipefail

DATA="${PGDATA_DIR:-$PWD/.pgdata}"
PORT="${PGPORT:-5433}"
URL="postgres://fantasma@localhost:${PORT}/fantasma"

case "${1:-}" in
  start)
    [ -d "$DATA" ] || initdb --auth=trust --username=fantasma --encoding=UTF8 "$DATA" >/dev/null
    pg_ctl -D "$DATA" status >/dev/null 2>&1 ||
      pg_ctl -D "$DATA" -o "-p $PORT -c listen_addresses=localhost -c unix_socket_directories=''" -l "$DATA/log" -w start >/dev/null
    createdb -h localhost -p "$PORT" -U fantasma fantasma 2>/dev/null || true
    echo "$URL"
    ;;
  stop) pg_ctl -D "$DATA" -w stop >/dev/null ;;
  url) echo "$URL" ;;
  *) echo "usage: $0 start|stop|url" >&2; exit 2 ;;
esac
