#!/usr/bin/env bash
# generate.sh [swift] [typescript] [kotlin]: generates the SDKs named, or all of them.
set -euo pipefail
cd "$(dirname "$0")/.."
[ $# -gt 0 ] || set -- swift typescript kotlin

out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
jq -f sdk/v1.jq api/openapi.json > "$out/v1.json"

quietly() {
  "$@" > "$out/log" 2>&1 || { cat "$out/log"; exit 1; }
}

# generate <language> <generator> <properties> [<option>...]
generate() {
  # A union of one variant stays a union, for the variants to come.
  quietly openapi-generator-cli generate --openapi-normalizer SIMPLIFY_ONEOF_ANYOF=false --generator-name "$2" --input-spec "$out/v1.json" --output "$out/$1" \
    --additional-properties "$3" "${@:4}"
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
      generate swift swift6 "$(IFS=,; echo "${options[*]}")"
      rm -rf sdk/swift/Fantasma
      cp -r "$out/swift/Sources/Fantasma" sdk/swift/Fantasma
      ;;
    typescript)
      generate typescript typescript-fetch importFileExtension=.js
      rm -rf sdk/typescript/src
      mkdir -p sdk/typescript/src
      cp -r "$out/typescript"/{apis,models,index.ts,runtime.ts} sdk/typescript/src
      ;;
    kotlin)
      options=(
        packageName=fantasma
        library=jvm-okhttp4
        serializationLibrary=kotlinx_serialization
        useCoroutines=true
        enumPropertyNaming=UPPERCASE
        generateOneOfAnyOfWrappers=true
        # An app built today reads the answers of a newer server.
        enumUnknownDefaultCase=true
      )
      # The patch must match the generator's own templates to the letter, so an upgrade that changes those lines stops here.
      quietly openapi-generator-cli author template --generator-name kotlin --output "$out/templates"
      quietly patch --directory "$out/templates" --strip 1 --fuzz 0 --forward --input "$PWD/sdk/kotlin/templates.patch"
      generate kotlin kotlin "$(IFS=,; echo "${options[*]}")" --template-dir "$out/templates" \
        --type-mappings AnyType=JsonElement,object=JsonElement --import-mappings JsonElement=kotlinx.serialization.json.JsonElement
      rm -rf sdk/kotlin/src
      mkdir -p sdk/kotlin/src/main
      cp -r "$out/kotlin/src/main/kotlin" sdk/kotlin/src/main
      ;;
    *)
      echo "no SDK for $language" >&2
      exit 1
      ;;
  esac
done
