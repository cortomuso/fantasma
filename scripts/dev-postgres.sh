#!/usr/bin/env bash
set -euo pipefail

DATA="${PGDATA_DIR:-$PWD/.pgdata}"
PORT="${PGPORT:-5433}"
URL="postgres://fantasma@localhost:${PORT}/fantasma"

case "${1:-}" in
  start)
    [ -d "$DATA" ] || initdb --auth=trust --username=fantasma --encoding=UTF8 "$DATA" >/dev/null
    if [ ! -f "$DATA/server.crt" ]; then
      openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 3650 \
        -subj "/CN=fantasma dev CA" -addext "basicConstraints=critical,CA:TRUE" \
        -addext "keyUsage=critical,keyCertSign" \
        -keyout "$DATA/ca.key" -out "$DATA/ca.crt" 2>/dev/null
      openssl req -new -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -subj "/CN=localhost" -keyout "$DATA/server.key" -out "$DATA/server.csr" 2>/dev/null
      openssl x509 -req -in "$DATA/server.csr" -CA "$DATA/ca.crt" -CAkey "$DATA/ca.key" \
        -days 3650 -out "$DATA/server.crt" \
        -extfile <(printf "subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n") 2>/dev/null
      chmod 600 "$DATA/server.key" "$DATA/ca.key"
    fi
    pg_ctl -D "$DATA" status >/dev/null 2>&1 ||
      pg_ctl -D "$DATA" -o "-p $PORT -c listen_addresses=localhost -c unix_socket_directories='' -c ssl=on -c ssl_cert_file=$DATA/server.crt -c ssl_key_file=$DATA/server.key" -l "$DATA/log" -w start >/dev/null
    createdb -h localhost -p "$PORT" -U fantasma fantasma 2>/dev/null || true
    echo "$URL"
    ;;
  stop) pg_ctl -D "$DATA" -w stop >/dev/null ;;
  url) echo "$URL" ;;
  cert) echo "$DATA/ca.crt" ;;
  kek)
    # The dev key-encryption key; it seals the signing keys stored in this database.
    mkdir -p "$DATA"
    [ -f "$DATA/kek" ] || (umask 077 && openssl rand -base64 32 > "$DATA/kek")
    cat "$DATA/kek"
    ;;
  *) echo "usage: $0 start|stop|url|cert|kek" >&2; exit 2 ;;
esac
