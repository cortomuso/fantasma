#!/usr/bin/env bash
# Follows the pages: runs their shell blocks as written, against the image, with invented players.
# A block that needs the network or a real domain is marked `by-hand` on its page.
set -euo pipefail

root=$PWD
work=$(mktemp -d)
# shellcheck source=scripts/sign-in.sh
source scripts/sign-in.sh
cleanup() {
  code=$?
  [ $code = 0 ] || docker compose logs fantasma || true
  docker compose down --volumes >/dev/null 2>&1 || true
  docker rmi "ghcr.io/cortomuso/fantasma:$FANTASMA_VERSION" >/dev/null 2>&1 || true
  rm -rf "$work"
  exit $code
}

# block PAGE NAME: the shell block of the page with that name.
block() {
  awk -v name="$2" '
    /^ *```/ { if (on) exit; on = $0 ~ "^ *```sh," name "$"; found += on; indent = index($0, "`"); next }
    on { print substr($0, indent) }
    END { exit !found }' "$root/docs/src/$1.md"
}

used=$(grep -oE '\$\(block [a-z-]+ [a-z-]+\)' docs/run.sh | sed 's/.*block //; s/)//' | sort -u)
written=$(cd docs/src && grep -oE '```sh.*' ./*.md | sed -E 's|^\./(.*)\.md:```sh,?|\1 |' | grep -v ' by-hand$' | sort -u)
diff <(echo "$used") <(echo "$written") || { echo "a shell block on a page is not run here"; exit 1; }

cd "$work"
export COMPOSE_PROJECT_NAME=fantasma-docs FANTASMA_VERSION=docs
docker load -q < "$(nix build "$root#image" --no-link --print-out-paths)"
docker tag fantasma:latest "ghcr.io/cortomuso/fantasma:$FANTASMA_VERSION"
cp "$root/docs/src/compose.yaml" .
trap cleanup EXIT

eval "$(block server start)"
[ "$(eval "$(block server ready)")" = 204 ]
eval "$(block server create-client)" | jq -e .client_id
docker compose exec -T postgres psql -U fantasma --quiet --set ON_ERROR_STOP=1 < "$root/example/test/registry.sql"
seasons=$(curl http://localhost:8080/v1/seasons)
eval "$(block server backup)"
docker compose exec -T postgres dropdb -U fantasma --force fantasma
eval "$(block server restore)"
[ "$(eval "$(block server ready)")" = 204 ]
[ "$(curl http://localhost:8080/v1/seasons)" = "$seasons" ]

sign_in_to_fantasma

eval "$(block sign-in register-phone)" > app
sign_in "$(jq -r .client_id app)" com.example.app:/signed-in | jq -e .refresh_token >/dev/null

eval "$(block sign-in register-web)" > app
CLIENT_ID=$(jq -r .client_id app)
# shellcheck disable=SC2034
REGISTRATION_TOKEN=$(jq -r .registration_access_token app)
sign_in "$CLIENT_ID" http://127.0.0.1:5173/ | jq -e '.refresh_token == null and (.scope | contains("offline_access") | not)'
eval "$(block sign-in add-grant)" | jq -e '.grant_types | contains(["refresh_token"])'
# shellcheck disable=SC2034
REFRESH_TOKEN=$(sign_in "$CLIENT_ID" http://127.0.0.1:5173/ | jq -r .refresh_token)
TOKEN=$(eval "$(block sign-in refresh)" | jq -er .access_token)

create() { curl --oauth2-bearer "$TOKEN" --json "$2" "http://localhost:8080/v1/$1" | jq -er .id; }
league=$(create leagues '{"name": "My league", "display_name": "Someone"}')
season=leagues/$league/seasons/$(create "leagues/$league/seasons" "{\"season_id\": $(jq '.seasons[0].id' <<< "$seasons")}")
team=$(create "$season/teams" '{"name": "My team"}')
# The first player of the registry is in no squad.
for player in $(curl 'http://localhost:8080/v1/players?limit=4' | jq -r '.players[1:][].id'); do
  curl --oauth2-bearer "$TOKEN" --json "{\"player_id\": \"$player\", \"price\": 1}" "http://localhost:8080/v1/$season/teams/$team/players" >/dev/null
done

eval "$(block index server)"
eval "$(block index publisher)"
eval "$(block index follow)"
eval "$(block index formulas)"
eval "$(block index fantavoti)"
for _ in {1..20}; do
  eval "$(block index results)" | tee results
  ! jq -e '.status == "scored"' results || exit 0
  sleep 1
done
echo "the matchday was not scored" && exit 1
