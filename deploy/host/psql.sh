#!/usr/bin/env bash
# fantasma-psql: psql on Fantasma's database. The password goes through the environment, because
# every user of a computer can read the arguments of a command.
set -euo pipefail

url=$(sed -n 's/^FANTASMA_DATABASE_URL=//p' /etc/fantasma/env)
[[ $url =~ ^([a-z]+://[^:@/]+):([^@/]+)(@.*)$ ]] || { echo "FANTASMA_DATABASE_URL has no user and password." >&2; exit 1; }
# printf turns %40 into @. A backslash of the password itself is doubled first, so it stays.
password=${BASH_REMATCH[2]//\\/\\\\}
PGPASSWORD=$(printf '%b' "${password//%/\\x}")
export PGPASSWORD
exec psql "${BASH_REMATCH[1]}${BASH_REMATCH[3]}" "$@"
