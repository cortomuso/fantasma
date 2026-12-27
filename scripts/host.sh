#!/usr/bin/env bash
# host.sh prod|staging < settings: sets up the server. deploy/host/env.example shows the settings.
set -euo pipefail

server=$(scripts/server.sh "$@")
[ ! -t 0 ] || { echo "Send the settings from your password manager: <command that prints them> | just host $1" >&2; exit 2; }

echo "Setting up $1."
tar --create --directory deploy host |
  ssh "$server" 'rm -rf /root/fantasma && mkdir /root/fantasma && tar --extract --no-same-owner --directory /root/fantasma'
ssh "$server" /root/fantasma/host/setup.sh
