#!/usr/bin/env bash
# publish-image.sh <version> <sbom.json>: pushes the image, writes its SBOM and prints its digest.
set -euo pipefail

version=$1
sbom=$2
REPOSITORY="${REPOSITORY:-docker://ghcr.io/cortomuso/fantasma}"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

gzip -dc "$(nix build .#image --no-link --print-out-paths)" > "$work/image.tar"
syft scan -q "docker-archive:$work/image.tar" -o "cyclonedx-json=$sbom"
jq -e --arg version "$version" \
    'any(.components[]; .name == "fantasma" and .version == $version)' "$sbom" >/dev/null ||
    { echo "the image does not hold fantasma $version" >&2; exit 1; }

skopeo --insecure-policy copy -q --digestfile "$work/digest" "docker-archive:$work/image.tar" "$REPOSITORY:$version" >&2
skopeo --insecure-policy copy -q --preserve-digests "$REPOSITORY:$version" "$REPOSITORY:latest" >&2
cat "$work/digest"
