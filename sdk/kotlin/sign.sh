#!/usr/bin/env bash
# sign.sh <folder>: signs each file of a Maven repository with SIGNING_KEY and SIGNING_PASSWORD.
set -euo pipefail

GNUPGHOME=$(mktemp -d)
export GNUPGHOME
trap 'gpgconf --kill all; rm -rf "$GNUPGHOME"' EXIT
gpg --quiet --batch --import <<< "$SIGNING_KEY"

find "$1" -type f \( -name '*.jar' -o -name '*.pom' -o -name '*.module' \) -print0 | while IFS= read -r -d '' file; do
  gpg --quiet --batch --yes --pinentry-mode loopback --passphrase-fd 3 --armor --detach-sign "$file" 3< <(printf '%s' "$SIGNING_PASSWORD")
done
