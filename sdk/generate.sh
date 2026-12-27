#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
jq -f sdk/v1.jq api/openapi.json > "$out/v1.json"

options=(
  projectName=Fantasma
  responseAs=AsyncAwait
  # An app built today reads the answers of a newer server.
  enumUnknownDefaultCase=true
  oneOfUnknownDefaultCase=true
  # The server checks the limits.
  validatable=false
)
# A union of one variant stays a union, for the variants to come.
openapi-generator-cli generate --openapi-normalizer SIMPLIFY_ONEOF_ANYOF=false --generator-name swift6 --input-spec "$out/v1.json" --output "$out/swift" \
  --additional-properties "$(IFS=,; echo "${options[*]}")" > "$out/log" 2>&1 || { cat "$out/log"; exit 1; }
rm -rf sdk/swift/Fantasma
cp -r "$out/swift/Sources/Fantasma" sdk/swift/Fantasma
