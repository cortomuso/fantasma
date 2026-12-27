#!/usr/bin/env bash
# run.sh browse|serve: starts the image, a mail catcher and the example, then signs in with a browser
# or leaves them running. The database is new each time and its players are invented.
set -euo pipefail
mode=$1
server=http://localhost:18082
app=http://127.0.0.1:5173
mail=http://127.0.0.1:18025
# An app that goes on to another origin once Fantasma has sent the person back.
elsewhere=http://127.0.0.1:5174

work=$(mktemp -d)
cleanup() {
  code=$?
  [ $code = 0 ] || docker logs fantasma-example || true
  docker rm --force fantasma-example >/dev/null 2>&1 || true
  # shellcheck disable=SC2046
  kill $(jobs -p) 2>/dev/null || true
  wait
  rm -rf "$work"
  exit $code
}
trap cleanup EXIT
trap exit INT TERM

docker load -q < "$(nix build .#image --no-link --print-out-paths)"

cp example/{package.json,package-lock.json,tsconfig.json,index.html,serve.js,app.ts,signin.ts} "$work"
package=$(sdk/typescript/pack.sh "$work")

url=$(scripts/dev-postgres.sh start)
psql "$url" --quiet --command 'DROP DATABASE IF EXISTS fantasma_example WITH (FORCE)' --command 'CREATE DATABASE fantasma_example'
url=${url%/*}/fantasma_example

mailpit --quiet --listen "${mail#http://}" --smtp 127.0.0.1:11025 &
docker run -d --name fantasma-example --network host \
  -e FANTASMA_DATABASE_URL="$url" \
  -e FANTASMA_LISTEN="127.0.0.1:${server##*:}" \
  -e FANTASMA_PUBLIC_URL="$server" \
  -e FANTASMA_MIGRATE=true \
  -e FANTASMA_KEY_ENCRYPTION_KEY="$(scripts/dev-postgres.sh kek)" \
  -e FANTASMA_SMTP_URL=smtp://127.0.0.1:11025 \
  fantasma:latest >/dev/null
curl -fsS --retry 50 --retry-delay 1 --retry-all-errors --retry-max-time 20 "$server/readyz" 2>/dev/null

psql "$url" --quiet --set ON_ERROR_STOP=1 --file example/test/registry.sql
register() {
  docker exec -e FANTASMA_DATABASE_URL="$url" fantasma-example /bin/fantasma create-client --name "$1" --redirect-uri "$2" | jq -r .client_id
}
client=$(register Example "$app/")
other=$(register Elsewhere "$elsewhere/callback")

cat > "$work/config.ts" <<TS
export const server = '$server'
export const clientId = '$client'
TS
(cd "$work" && npm ci --ignore-scripts --no-audit --no-fund && npm install --no-save --ignore-scripts --no-audit --no-fund "$package" && npx tsc)
(cd "$work" && exec node serve.js) &

if [ "$mode" = serve ]; then
  echo "The app is at $app and the mail it sends at $mail"
  wait
fi
node example/test/browse.js "$CHROME" "$app" "$mail" "$server" "$elsewhere" "$other"
