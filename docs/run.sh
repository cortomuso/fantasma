#!/usr/bin/env bash
# Follows the pages: runs their shell blocks as written, against the image, with invented players.
# A block that needs the network or a real domain is marked `by-hand` on its page.
set -euo pipefail

root=$PWD
work=$(mktemp -d)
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

# On the pages an error is an answer to read. Here it stops the run.
curl() { command curl --fail-with-body --silent --show-error "$@"; }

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

visit() { curl --cookie jar --cookie-jar jar --header 'Origin: http://localhost:8080' "$@"; }

# A person signs in to Fantasma by email, as the pages have no block for it.
visit http://localhost:8080/auth/email --data email=someone@example.test >/dev/null
mail=http://localhost:8025/api/v1/message/latest
link=$(curl --retry 10 --retry-delay 1 --retry-all-errors "$mail" 2>/dev/null | jq -r .Text | grep -oE 'token=[A-Za-z0-9_-]+')
visit http://localhost:8080/auth/email/verify --data "$link" >/dev/null

# sign_in CLIENT_ID REDIRECT_URI: presses Allow and prints the token response.
sign_in() {
  local verifier=dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk
  local query="response_type=code&client_id=$1&redirect_uri=$2&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM&code_challenge_method=S256&prompt=consent"
  query+='&scope=offline_access+leagues:read+leagues:write+fantavoti:write'
  local form token
  form=$(visit "http://localhost:8080/oauth/authorize?$query")
  token=$(grep -oP 'name="token" value="\K[^"]+' <<< "$form")
  next=$(visit http://localhost:8080/oauth/consent --data-urlencode "request=$query" --data "token=$token" --data decision=allow |
    grep -oP 'href="\K[^"]+' | sed 's/&amp;/\&/g')
  code=$(visit --output /dev/null --write-out '%{redirect_url}' "http://localhost:8080$next" | grep -oP 'code=\K[^&]+')
  curl http://localhost:8080/oauth/token --data grant_type=authorization_code --data "client_id=$1" \
    --data-urlencode "redirect_uri=$2" --data "code=$code" --data "code_verifier=$verifier"
}

eval "$(block sign-in register-phone)" > app
sign_in "$(jq -r .client_id app)" com.example.app:/signed-in | jq -e .refresh_token >/dev/null

eval "$(block sign-in register-web)" > app
CLIENT_ID=$(jq -r .client_id app)
REGISTRATION_TOKEN=$(jq -r .registration_access_token app)
sign_in "$CLIENT_ID" http://127.0.0.1:5173/ | jq -e '.refresh_token == null and (.scope | contains("offline_access") | not)'
eval "$(block sign-in add-grant)" | jq -e '.grant_types | contains(["refresh_token"])'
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
