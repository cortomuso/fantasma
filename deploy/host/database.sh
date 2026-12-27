# shellcheck shell=bash
# Sets `url` to the address of Fantasma's database without its password, and puts the password in the
# environment, because every user of a computer can read the arguments of a command.
url=$(sed -n 's/^FANTASMA_DATABASE_URL=//p' /etc/fantasma/env)
[[ $url =~ ^([a-z]+://[^:@/]+):([^@/]+)(@.*)$ ]] || { echo "FANTASMA_DATABASE_URL has no user and password." >&2; exit 1; }
url=${BASH_REMATCH[1]}${BASH_REMATCH[3]}
# printf turns %40 into @. A backslash of the password itself is doubled first, so it stays.
PGPASSWORD=${BASH_REMATCH[2]//\\/\\\\}
PGPASSWORD=$(printf '%b' "${PGPASSWORD//%/\\x}")
export PGPASSWORD
