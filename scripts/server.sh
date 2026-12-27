#!/usr/bin/env bash
# server.sh prod|staging: prints where ssh finds the server, like root@203.0.113.10.
set -euo pipefail

case "${1:-}" in
  prod | staging) ;;
  *) echo "The environment is prod or staging, not '${1:-}'." >&2; exit 2 ;;
esac
name=FANTASMA_SSH_${1^^}
[ -n "${!name:-}" ] || { echo "Set $name to the server's SSH address, like root@203.0.113.10." >&2; exit 2; }
echo "${!name}"
