#!/usr/bin/env bash
# Builds the site into target/docs, and fails if a page has a hole or a dead link.
set -euo pipefail

fail() {
  echo "$1" >&2
  exit 1
}

undescribed=$(jq -r '.paths | to_entries[] | .key as $path | .value | to_entries[] | select(.value.summary == null) | "\(.key) \($path)"' api/openapi.json)
[ -z "$undescribed" ] || fail "no summary, so no text in the reference: $undescribed"

jq -r -f docs/api.jq api/openapi.json > docs/src/api.md

# mdBook only logs a file it cannot include, and prints nothing for a missing anchor.
log=$(mdbook build docs 2>&1) || fail "$log"
! grep -E 'ERROR|WARN' <<< "$log" || fail "mdBook could not build a page"
! grep -lPzo '<code[^>]*>\s*</code>' target/docs/*.html || fail "a code block is empty: is its anchor still in example/?"

jq -r '.paths | to_entries[] | .key as $path | .value | keys[] | "\(ascii_upcase) <code>\($path)</code>"' api/openapi.json |
  while read -r operation; do
    grep -qF ">$operation</a>" target/docs/api.html || fail "missing from the reference: $operation"
  done

# Links to this repository are checked against the files here, and those under the address of the site against its build.
lychee --offline --no-progress --include-fragments --root-dir "$PWD/target/docs" \
  --remap "file://$PWD/target/docs/fantasma file://$PWD/target/docs" \
  --remap "https://github.com/cortomuso/fantasma/blob/main/ file://$PWD/" \
  'target/docs/*.html'
