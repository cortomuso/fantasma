#!/usr/bin/env bash
set -euo pipefail

# 22 MiB since #197: the image measured 21,155,840 bytes on 2027-01-02. aws-lc is 2.1 MB of it
# (#67): built for size it saves them, but then checks a token 5 times slower.
IMAGE_BUDGET_BYTES="${IMAGE_BUDGET_BYTES:-23068672}"
P99_BUDGET_MS="${P99_BUDGET_MS:-25}"
MIN_RPS="${MIN_RPS:-3000}"
MEMORY_BUDGET_MIB="${MEMORY_BUDGET_MIB:-64}"
PORT="${SMOKE_PORT:-18081}"
BASE="http://127.0.0.1:$PORT"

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
  -e FANTASMA_KEY_ENCRYPTION_KEY="$(scripts/dev-postgres.sh kek)" \
  -e FANTASMA_LOG_FORMAT=json \
  -e RUST_LOG=warn \
  fantasma:latest >/dev/null
trap 'docker logs fantasma-smoke; docker stop fantasma-smoke >/dev/null' EXIT

ready=false
for _ in $(seq 50); do
  if curl -fsS "$BASE/readyz"; then ready=true; break; fi
  sleep 0.2
done
$ready

out=$(mktemp)
oha -z 10s -c 50 --no-tui --output-format json "$BASE/readyz" > "$out" &
sleep 8
memory=$(docker stats --no-stream --format '{{.MemUsage}}' fantasma-smoke | awk '{print $1}')
wait
report=$(cat "$out")
memory_mib=$(numfmt --from=iec-i --to-unit=Mi "${memory%B}")
echo "memory under load: ${memory_mib} MiB, budget ${MEMORY_BUDGET_MIB} MiB"
[ "$memory_mib" -le "$MEMORY_BUDGET_MIB" ]
jq -c '{rps: (.summary.requestsPerSec | floor), success: .summary.successRate, p50_ms: (.latencyPercentiles.p50 * 1000), p99_ms: (.latencyPercentiles.p99 * 1000), codes: .statusCodeDistribution}' <<<"$report"
jq -e --argjson budget "$P99_BUDGET_MS" --argjson rps "$MIN_RPS" '
  .summary.successRate == 1
  and (.statusCodeDistribution | keys == ["204"])
  and .latencyPercentiles.p99 * 1000 <= $budget
  and .summary.requestsPerSec >= $rps
' <<<"$report" >/dev/null || { echo "readyz under load misses the budget: p99 <= ${P99_BUDGET_MS} ms, >= ${MIN_RPS} req/s, only 204s"; exit 1; }
echo "ready and within budget"
