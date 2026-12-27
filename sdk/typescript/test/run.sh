#!/usr/bin/env bash
# Installs the package in an empty project, then runs the check and the code of the README against the mock.
set -euo pipefail
cd "$(dirname "$0")"

exec {mock}< <(exec node ../../mock.mjs)
mock_pid=$!
app=$(mktemp -d)
trap 'kill "$mock_pid"; rm -rf "$app"' EXIT
read -r url <&"$mock"

cp check.ts "$app"
sed -n '/^```ts$/,/^```$/{/^```/!p}' ../README.md | sed "s|https://fantasma.example|$url/today|" > "$app/readme.ts"
tarball=$(../pack.sh "$app")
cd "$app"
echo '{ "private": true, "type": "module" }' > package.json
npm install --ignore-scripts --offline --no-audit --no-fund "$tarball"
tsc --strict --target es2022 --lib es2022,dom --module nodenext check.ts readme.ts
for node in "$OLDEST_NODE" node; do
  "$node" --version
  "$node" check.js "$url"
  "$node" readme.js
done
