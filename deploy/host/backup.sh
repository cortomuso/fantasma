#!/usr/bin/env bash
# Run by fantasma-backup.service. `backup.sh` sends an encrypted copy of the database to the bucket.
# `backup.sh after` runs when that has ended in any way, and tells Healthchecks how.
set -euo pipefail

# postgres:18, because pg_dump refuses a server that is newer than itself.
POSTGRES=docker.io/library/postgres@sha256:6ffe8a1f493d046f17c6ba72238347d9b9c63bf90d1dd385ecee394942eaf8bc
# The exit code that the service counts as neither good nor bad.
SKIPPED=75

file=$CACHE_DIRECTORY/dump.age

setting() { sed -n "s/^FANTASMA_BACKUP_$1=//p" /etc/fantasma/backup; }
fail() { echo "No backup was made: $1" >&2; exit 1; }

backup() {
  [ -f /etc/fantasma/backup ] || fail "the settings of this server have no FANTASMA_BACKUP_ lines."
  exec 9> /run/fantasma-deploy.lock
  flock --nonblock 9 || { echo "A deploy is running, so this backup is skipped. The next one comes within the hour."; exit $SKIPPED; }

  # shellcheck source=deploy/host/database.sh
  source /usr/local/lib/fantasma/database.sh
  # The dump of a wrong or empty database is a good file too.
  psql "$url" --no-psqlrc --quiet --output /dev/null --command 'SELECT FROM _sqlx_migrations' ||
    fail "Fantasma's tables could not be read."

  # Without --log-driver none, Podman writes the unencrypted dump to the journal. Without a cgroup of
  # its own, the container stops with the service.
  SECONDS=0
  podman --events-backend none run --rm --replace --name fantasma-backup --log-driver none --cgroups disabled --network host \
    --read-only --image-volume ignore --cap-drop all --security-opt no-new-privileges \
    --env PGPASSWORD --volume /etc/fantasma/database-ca.pem:/etc/fantasma/database-ca.pem:ro \
    --entrypoint pg_dump $POSTGRES --format custom --dbname "$url" |
    age --recipient "$(setting RECIPIENT)" > "$file" || fail "pg_dump or age stopped with an error."
  local dumped=$SECONDS

  local name sha256 md5 answer status
  name=fantasma-$(date --utc +%Y%m%dT%H%M%SZ).dump.age
  sha256=$(sha256sum < "$file")
  # S3 wants this one for files that it locks.
  md5=$(openssl md5 -binary "$file" | base64)
  # The keys go through stdin. A redirect counts as a failure, so only 200 is good.
  answer=$(curl --silent --show-error --retry 3 --connect-timeout 20 --speed-limit 1000 --speed-time 60 \
    --aws-sigv4 "aws:amz:$(setting REGION):s3" --header "x-amz-content-sha256: ${sha256%% *}" --header "Content-MD5: $md5" \
    --write-out '\n%{http_code}' --upload-file "$file" --config - "$(setting BUCKET_URL)/$name" \
    <<< "user = \"$(setting ACCESS_KEY):$(setting SECRET_KEY)\"") || fail "the storage could not be reached."
  status=${answer##*$'\n'}
  [ "$status" = 200 ] || fail "the storage answered $status$(sed -n 's/.*<Code>\([^<]*\)<.*/ (\1)/p' <<< "$answer")."

  echo "Backup sent: $name, $(stat --format %s "$file" | numfmt --to si --suffix B). The dump took $dumped s and the upload $((SECONDS - dumped)) s."
}

after() {
  rm --force "$file"
  local url
  url=$(setting CHECK_URL)
  case $SERVICE_RESULT/$EXIT_STATUS in
    success/"$SKIPPED") return ;;
    success/*) ;;
    *) url+=/fail ;;
  esac
  curl --fail --silent --show-error --max-time 10 --retry 5 --output /dev/null --config - <<< "url = \"$url\"" ||
    echo "Healthchecks did not get the message about this backup." >&2
}

"${1:-backup}"
