#!/usr/bin/env bash
# deploy.sh prod|staging VERSION [--no-migrate]
set -euo pipefail

IMAGE=ghcr.io/cortomuso/fantasma
REPO=cortomuso/fantasma

usage() { echo "usage: just deploy prod|staging VERSION [--no-migrate]" >&2; exit 2; }
fail() { echo "$1" >&2; exit 1; }

[ $# = 2 ] || [ $# = 3 ] || usage
version=$2
migrate=migrate
if [ $# = 3 ]; then
  [ "$3" = --no-migrate ] || usage
  migrate=no-migrate
fi
server=$(scripts/server.sh "$1")

echo "Checking that $REPO built and signed version $version."
verified=$(gh attestation verify "oci://$IMAGE:$version" --repo "$REPO" \
  --signer-workflow "$REPO/.github/workflows/release.yml" --source-ref refs/heads/main --format json) ||
  fail "The signature of version $version could not be verified. The server was not contacted."
# The digest that the signature covers, so what runs is what was checked, even if the tag moves.
digest=$(jq -er '[.[].verificationResult.statement.subject[].digest.sha256] | unique
  | select(length == 1)[0] | select(test("^[0-9a-f]{64}$"))' <<< "$verified") ||
  fail "The signature of version $version does not name one image. The server was not contacted."

echo "Deploying $version to $1: $IMAGE@sha256:$digest"
# shellcheck disable=SC2029
ssh "$server" "bash -s -- $IMAGE@sha256:$digest $migrate" < deploy/host/roll.sh ||
  fail "The deploy of $version to $1 did not finish."
echo "Done. Both copies run $version."
