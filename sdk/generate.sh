#!/usr/bin/env bash
# generate.sh [swift] [typescript]: generates the SDKs named, or all of them.
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || set -- swift typescript

out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
jq -f sdk/v1.jq api/openapi.json > "$out/v1.json"

generate() {
  local language=$1 generator=$2
  shift 2
  # A union of one variant stays a union, for the variants to come.
  openapi-generator-cli generate --openapi-normalizer SIMPLIFY_ONEOF_ANYOF=false --generator-name "$generator" --input-spec "$out/v1.json" --output "$out/$language" \
    --additional-properties "$(IFS=,; echo "$*")" > "$out/log" 2>&1 || { cat "$out/log"; exit 1; }
}

for language in "$@"; do
  case $language in
    swift)
      options=(
        projectName=Fantasma
        responseAs=AsyncAwait
        # An app built today reads the answers of a newer server.
        enumUnknownDefaultCase=true
        oneOfUnknownDefaultCase=true
        # The server checks the limits.
        validatable=false
      )
      generate swift swift6 "${options[@]}"
      rm -rf sdk/swift/Fantasma
      cp -r "$out/swift/Sources/Fantasma" sdk/swift/Fantasma
      ;;
    typescript)
      generate typescript typescript-fetch importFileExtension=.js
      rm -rf sdk/typescript/src
      mkdir -p sdk/typescript/src
      cp -r "$out/typescript"/{apis,models,index.ts,runtime.ts} sdk/typescript/src
      ;;
    *)
      echo "no SDK for $language" >&2
      exit 1
      ;;
  esac
done
