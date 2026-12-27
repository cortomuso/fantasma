#!/usr/bin/env bash
# publish.sh <version>: publishes the package from GitHub Actions, unless npm already has this version.
set -euo pipefail
cd "$(dirname "$0")"

release="@cortomuso/fantasma@$1"
published=$(npm view @cortomuso/fantasma versions --json)
if jq -e --arg version "$1" '[.] | flatten | index($version)' <<< "$published" > /dev/null; then
  echo "npm already has $release"
  exit 0
fi

out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
tarball=$(./pack.sh "$out")
packed=$(tar -xOf "$tarball" package/package.json | jq -r '.name + "@" + .version')
[ "$packed" = "$release" ] || { echo "the package is $packed, not $release" >&2; exit 1; }
npm publish "$tarball" --provenance
