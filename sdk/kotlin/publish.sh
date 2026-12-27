#!/usr/bin/env bash
# publish.sh <folder> <version>: publishes a signed Maven repository with CENTRAL_USERNAME and CENTRAL_PASSWORD, unless Maven Central already has this version.
set -euo pipefail
folder=$(realpath "$1")
version=$2
group=$(sed -n 's/^group=//p' "$(dirname "$0")/gradle.properties")

# central <path> [<curl option>...]
central() {
  curl --silent --show-error --fail-with-body "${CENTRAL_URL:-https://central.sonatype.com}/api/v1/publisher/$1" "${@:2}" \
    --header @<(printf 'Authorization: Bearer %s' "$(printf '%s' "$CENTRAL_USERNAME:$CENTRAL_PASSWORD" | base64 --wrap 0)")
}

release="$group:fantasma:$version"
published=$(central "published?namespace=$group&name=fantasma&version=$version" --retry 5)
if jq -e '.published == true' <<< "$published" > /dev/null; then
  echo "Maven Central already has $release"
  exit 0
fi

out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
cd "$folder"
# It has no folder for the release when the package has another version.
zip --quiet --recurse-paths "$out/bundle.zip" "${group//.//}/fantasma/$version"
id=$(central "upload?name=$release&publishingType=AUTOMATIC" --form "bundle=@$out/bundle.zip")
echo "deployment $id"

state=''
while [ "$state" != PUBLISHED ]; do
  sleep "${CENTRAL_WAIT:-10}"
  status=$(central "status?id=$id" --request POST --retry 5)
  now=$(jq -er .deploymentState <<< "$status")
  [ "$now" = "$state" ] || echo "$now"
  state=$now
  [ "$state" != FAILED ] || { jq . <<< "$status" >&2; exit 1; }
done
