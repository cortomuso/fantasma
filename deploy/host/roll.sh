#!/usr/bin/env bash
# roll.sh IMAGE@DIGEST migrate|no-migrate: runs on the server, sent by scripts/deploy.sh.
# Moves the two copies to the image one at a time, and stops at the first failure.
set -euo pipefail

# The balancer asks every 5 seconds and wants two good answers.
BALANCER_SECONDS=15

fail() { echo "$1" >&2; exit 1; }

ready() {
  [ "$(curl --silent --max-time 2 --output /dev/null --write-out '%{http_code}' "http://$address:$1/readyz")" = 204 ]
}

restart() {
  # The caller tests this function, so a failure here does not stop the script by itself.
  podman tag "$image" "localhost/fantasma:$1" || return 1
  if ready "$1"; then
    echo "Copy $1: replacing it. It serves for 20 more seconds, while the balancer moves to the other copy."
  else
    echo "Copy $1: starting it."
  fi
  systemctl restart "fantasma@$1" || true
  for _ in {1..60}; do
    if ready "$1"; then
      echo "Copy $1: ready. Waiting $BALANCER_SECONDS seconds for the balancer to use it again."
      sleep $BALANCER_SECONDS
      return
    fi
    sleep 1
  done
  echo "Copy $1 is not ready after 60 seconds. The last lines of its log:" >&2
  journalctl --unit "fantasma@$1" --lines 10 --output cat >&2
  return 1
}

main() {
  image=$1
  exec 9> /run/fantasma-deploy.lock
  if ! flock --nonblock 9; then
    echo "A backup or another deploy is running on this server. Waiting up to 10 minutes for it to end."
    flock --timeout 600 9 || fail "It is still running after 10 minutes. Nothing was changed."
  fi
  [ -f /etc/fantasma/env ] || fail "This server is not set up. Run \`just host\` first."
  address=$(sed -n 's/^FANTASMA_PRIVATE_ADDRESS=//p' /etc/fantasma/env)

  echo "Getting the image."
  podman pull --quiet "$image" >/dev/null || fail "The server could not get the image. Nothing was changed."

  if [ "$2" = migrate ]; then
    echo "Updating the database."
    podman run --rm --network host --env-file /etc/fantasma/env \
      --volume /etc/fantasma/database-ca.pem:/etc/fantasma/database-ca.pem:ro "$image" migrate ||
      fail "The database was not updated. Both copies still run what they ran before."
  fi

  local first=8080 second=8081
  # A copy that is down serves nobody, so it goes first.
  if ready 8080 && ! ready 8081; then
    first=8081 second=8080
  fi
  restart $first || fail "Stopped. Copy $second was not touched."
  restart $second || fail "Stopped. Copy $first runs the new version."
  podman image prune --force >/dev/null
}

# Bash reads this script from the connection while it runs, so it must have read all of it here.
main "$@" < /dev/null
exit
