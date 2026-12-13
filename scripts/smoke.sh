#!/usr/bin/env bash
set -euo pipefail

IMAGE_BUDGET_BYTES="${IMAGE_BUDGET_BYTES:-31457280}"
PORT="${SMOKE_PORT:-18081}"

image=$(nix build .#image --no-link --print-out-paths)
size=$(gzip -dc "$image" | wc -c)
echo "image: $size bytes, budget $IMAGE_BUDGET_BYTES"
[ "$size" -le "$IMAGE_BUDGET_BYTES" ]

docker load -q < "$image"
url=$(scripts/dev-postgres.sh start)
docker run -d --rm --name fantasma-smoke --network host \
  -e FANTASMA_DATABASE_URL="$url" \
  -e FANTASMA_LISTEN="127.0.0.1:$PORT" \
  -e FANTASMA_MIGRATE=true \
  -e FANTASMA_LOG_FORMAT=json \
  fantasma:latest >/dev/null
trap 'docker logs fantasma-smoke; docker stop fantasma-smoke >/dev/null' EXIT

for _ in $(seq 50); do
  if curl -fsS "http://127.0.0.1:$PORT/readyz"; then
    echo "ready"
    exit 0
  fi
  sleep 0.2
done
exit 1
