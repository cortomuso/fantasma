#!/usr/bin/env bash
# pack.sh <folder>: builds the npm package, puts its tarball in the folder and prints the path.
set -euo pipefail
folder=$(realpath "$1")
cd "$(dirname "$0")"

../generate.sh typescript >&2
package=$(mktemp -d)
trap 'rm -rf "$package"' EXIT
tsc --project . --outDir "$package/dist" >&2
cp README.md ../LICENSE "$package"
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' ../../Cargo.toml)
jq --arg version "$version" '{name, $version} + .' package.json > "$package/package.json"
echo "$folder/$(npm pack "$package" --ignore-scripts --silent --pack-destination "$folder")"
