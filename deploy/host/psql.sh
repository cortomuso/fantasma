#!/usr/bin/env bash
# fantasma-psql: psql on Fantasma's database.
set -euo pipefail

# shellcheck source=deploy/host/database.sh
source /usr/local/lib/fantasma/database.sh
exec psql "$url" "$@"
