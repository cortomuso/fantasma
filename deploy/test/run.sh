#!/usr/bin/env bash
# Sets up a virtual Debian server with `just host`, puts HAProxy in front of it as the balancer, and
# deploys to it with `just deploy`. Then it makes backups and breaks them. It needs KVM, Docker, the network and about 5 GB of free disk.
# Everything runs in a network of its own, so no port of this computer is used and nothing stays.
set -euo pipefail

VM_URL=https://cloud.debian.org/images/cloud/trixie/20261217-2695/debian-13-genericcloud-amd64-20261217-2695.qcow2
VM_SHA512=95353a3ba8480eb3560ccbb6cff82738d9d0fb066cc30fff9ce8d6978468f8cb82d5b935b8f150d3f481f33dba62be6b2236e7a79111e33569762269867a2e42
# The released version to upgrade from and to go back to. Its schema is older than the one here.
OLD=0.1.0

if [ "${1:-}" != inside ]; then
  mkdir -p target
  work=$(mktemp -d "$PWD/target/deploy-test.XXXXXX")
  cleanup() {
    docker rmi fantasma:never-ready >/dev/null 2>&1 || true
    rm -rf "${work:?}"
  }
  trap cleanup EXIT
  trap 'exit 1' INT TERM

  gzip -dc "$(nix build .#image --no-link --print-out-paths)" > "$work/new.tar"
  gzip -dc "$(nix build "git+file://$PWD?ref=refs/tags/v$OLD#image" --no-link --print-out-paths)" > "$work/old.tar"
  docker load --quiet < "$work/new.tar"
  # It starts and stays up, but answers on another port.
  docker build --quiet --tag fantasma:never-ready - <<< $'FROM fantasma:latest\nCMD ["serve", "--listen", "127.0.0.1:9999"]'
  docker save fantasma:never-ready > "$work/never-ready.tar"
  curl --fail --location --silent --show-error --output "$work/debian.qcow2" "$VM_URL"
  sha512sum --check --quiet <<< "$VM_SHA512  $work/debian.qcow2"

  pasta --quiet --config-net -- "$0" inside "$work"
  exit
fi

root=$PWD
work=$2
stop_all() {
  code=$?
  if [ $code != 0 ]; then
    echo "FAILED. The end of the server's console, HAProxy's log and the last deploy:"
    tail -n 15 "$work"/{console,haproxy,out}.log || true
  fi
  # shellcheck disable=SC2046
  kill $(jobs -p) 2>/dev/null || true
  wait
  exit $code
}
trap stop_all EXIT
trap 'exit 1' INT TERM

pass() { echo "PASS  $*"; }
die() { echo "FAIL  $*" >&2; exit 1; }
# until_ok SECONDS COMMAND...
until_ok() {
  local end=$((SECONDS + $1))
  shift
  until "$@" > "$work/last.log" 2>&1; do
    [ $SECONDS -lt $end ] || die "no success in time: $*: $(cat "$work/last.log")"
    sleep 0.5
  done
}

# The computer is 10.0.1.2 on the private network, and the server 10.0.1.15. The server's public
# side is behind QEMU's own router, and ports 2222 and 280xx lead to it.
ip tuntap add private0 mode tap
ip address add 10.0.1.2/24 dev private0
ip link set private0 up

# --- The database, which takes only TLS connections with a password.
certificate() { openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes "$@" 2>/dev/null; }
certificate -x509 -days 30 -subj "/CN=test database CA" -addext "keyUsage=critical,keyCertSign" -keyout "$work/ca.key" -out "$work/ca.pem"
certificate -subj /CN=database -keyout "$work/server.key" -out "$work/server.csr"
openssl x509 -req -in "$work/server.csr" -CA "$work/ca.pem" -CAkey "$work/ca.key" -days 30 -out "$work/server.crt" \
  -extfile <(echo "subjectAltName=IP:10.0.1.2") 2>/dev/null
# It has every character that means something in an address, in a shell or in printf.
password="$(openssl rand -hex 8)@:/?#%41 \"'\\x41\$HOME&"
printf '%s\n' "$password" > "$work/password"
# Postgres refuses to run as root, which this user looks like in here.
as_user() { unshare --user --map-user=1000 --map-group=1000 "$@"; }
as_user initdb --username=fantasma --pwfile="$work/password" --auth=scram-sha-256 "$work/postgres" >/dev/null
echo "hostssl all all 10.0.1.0/24 scram-sha-256" > "$work/postgres/pg_hba.conf"
as_user postgres -D "$work/postgres" -c listen_addresses=10.0.1.2 -c unix_socket_directories= -c max_connections=50 \
  -c ssl=on -c ssl_cert_file="$work/server.crt" -c ssl_key_file="$work/server.key" > "$work/postgres.log" 2>&1 &
export PGPASSWORD=$password
until_ok 20 psql "postgres://fantasma@10.0.1.2/postgres?sslmode=verify-full&sslrootcert=$work/ca.pem" --command 'CREATE DATABASE fantasma'

# --- The registry. The server is told that it is ghcr.io.
cat > "$work/registry.yml" <<YAML
version: 0.1
log: {level: error, accesslog: {disabled: true}}
storage: {filesystem: {rootdirectory: $work/registry}}
http: {addr: "10.0.1.2:5000"}
YAML
registry serve "$work/registry.yml" > "$work/registry.log" 2>&1 &
until_ok 20 curl --fail http://10.0.1.2:5000/v2/
push() {
  skopeo --insecure-policy copy --quiet --dest-tls-verify=false "docker-archive:$work/$1.tar" "docker://10.0.1.2:5000/fantasma:$2"
}
push old $OLD
push new 0.2.0
push never-ready 0.3.0

mailpit --quiet --listen 127.0.0.1:8025 --smtp 10.0.1.2:1025 &

# --- The balancer, with the settings that the page asks for. It sends a request once: HAProxy's
# usual retry a second later would hide a copy that is gone, and other balancers may not have it.
cat > "$work/haproxy.cfg" <<'CFG'
defaults
  mode http
  retries 0
  timeout connect 5s
  timeout client 30s
  timeout server 15s
frontend public
  bind 127.0.0.1:8080
  default_backend fantasma
backend fantasma
  balance roundrobin
  option forwardfor
  option httpchk GET /readyz
  http-check expect status 204
  default-server check inter 5s fall 2 rise 2
  server copy-8080 10.0.1.15:8080
  server copy-8081 10.0.1.15:8081
# In place of Healthchecks. The log shows which messages arrive.
frontend healthchecks
  bind 10.0.1.2:8000
  log stdout format raw local0
  log-format "%HM %HP"
  http-request return status 301 hdr Location http://10.0.1.2:8000/ if { path_beg /moved }
  http-request return status 200
CFG
haproxy -f "$work/haproxy.cfg" > "$work/haproxy.log" 2>&1 &

# --- The storage of the backups, with the bucket that docs/src/backup.md asks for.
mkdir "$work"/{s3,s3-versions,s3-users}
ROOT_ACCESS_KEY=owner ROOT_SECRET_KEY=owner-secret versitygw --port 10.0.1.2:7070 --region fr-par --iam-dir "$work/s3-users" \
  posix --versioning-dir "$work/s3-versions" "$work/s3" > "$work/s3.log" 2>&1 &
storage=$!
export AWS_ENDPOINT_URL=http://10.0.1.2:7070 AWS_REGION=fr-par AWS_PAGER=''
owner() { AWS_ACCESS_KEY_ID=owner AWS_SECRET_ACCESS_KEY=owner-secret aws s3api "$@"; }
until_ok 20 versitygw admin --access owner --secret owner-secret --endpoint-url $AWS_ENDPOINT_URL --region fr-par \
  create-user --access server --secret server-secret --role user
owner create-bucket --bucket backups --object-lock-enabled-for-bucket \
  --create-bucket-configuration LocationConstraint=fr-par > "$work/last.log"
owner put-object-lock-configuration --bucket backups --object-lock-configuration \
  '{"ObjectLockEnabled": "Enabled", "Rule": {"DefaultRetention": {"Mode": "COMPLIANCE", "Days": 30}}}'
owner put-bucket-policy --bucket backups --policy '{"Version": "2012-10-17", "Statement": [
  {"Effect": "Allow", "Principal": {"AWS": ["server"]}, "Action": "s3:PutObject", "Resource": "arn:aws:s3:::backups/*"}]}'
age-keygen -pq=false --output "$work/private.key" 2>/dev/null

# --- The server, as small as the real one. Passwords are on until `just host` turns them off.
ssh-keygen -q -t ed25519 -N '' -f "$work/key"
cat > "$work/user-data" <<YAML
#cloud-config
disable_root: false
ssh_pwauth: true
users:
  - name: root
    ssh_authorized_keys: ["$(cat "$work/key.pub")"]
write_files:
  - path: /etc/containers/registries.conf.d/test.conf
    content: |
      [[registry]]
      prefix = "ghcr.io/cortomuso/fantasma"
      location = "10.0.1.2:5000/fantasma"
      insecure = true
YAML
echo "instance-id: deploy-test" > "$work/meta-data"
cat > "$work/network-config" <<'YAML'
version: 2
ethernets:
  public: {match: {macaddress: "52:54:00:00:00:01"}, dhcp4: true}
  private: {match: {macaddress: "52:54:00:00:00:02"}, addresses: [10.0.1.15/24]}
YAML
xorriso -as mkisofs -quiet -volid cidata -joliet -rock -output "$work/seed.iso" "$work"/{user-data,meta-data,network-config} 2>/dev/null
qemu-img resize -q "$work/debian.qcow2" 6G
qemu-system-x86_64 -enable-kvm -cpu host -smp 1 -m 2048 -display none -serial "file:$work/console.log" \
  -drive "file=$work/debian.qcow2,if=virtio,discard=unmap" -drive "file=$work/seed.iso,if=virtio,format=raw,readonly=on" \
  -netdev user,id=public,hostfwd=tcp:127.0.0.1:2222-:22,hostfwd=tcp:127.0.0.1:28080-:8080,hostfwd=tcp:127.0.0.1:28081-:8081 \
  -device virtio-net-pci,netdev=public,mac=52:54:00:00:00:01 \
  -netdev tap,id=private,ifname=private0,script=no,downscript=no \
  -device virtio-net-pci,netdev=private,mac=52:54:00:00:00:02 > "$work/qemu.log" 2>&1 &

# --- What the scripts find on the laptop. `ssh` knows the server, and `gh` answers in the form of the real one.
mkdir "$work/bin"
real_ssh=$(command -v ssh)
cat > "$work/bin/ssh" <<SH
#!/usr/bin/env bash
echo "\$*" >> "$work/ssh.log"
exec "$real_ssh" -F none -p 2222 -i "$work/key" -o LogLevel=ERROR -o ConnectTimeout=5 -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$work/known_hosts" "\$@"
SH
signed=$work/signed
touch "$signed"
cat > "$work/bin/gh" <<SH
#!/usr/bin/env bash
[ "\$1 \$2 \${3%:*}" = "attestation verify oci://ghcr.io/cortomuso/fantasma" ] || exit 2
[ -e "$signed" ] || { echo "Error: no attestations found" >&2; exit 1; }
digest=\$(skopeo inspect --tls-verify=false --format '{{.Digest}}' "docker://10.0.1.2:5000/fantasma:\${3##*:}")
echo "[{\"verificationResult\": {\"statement\": {\"subject\": [{\"name\": \"ghcr.io/cortomuso/fantasma\", \"digest\": {\"sha256\": \"\${digest#sha256:}\"}}]}}}]"
SH
chmod +x "$work/bin"/*
export PATH=$work/bin:$PATH FANTASMA_SSH_STAGING=root@127.0.0.1

server() { ssh root@127.0.0.1 "$@"; }
# The recipes themselves, without the lines of the justfile that ask for the shared Postgres.
host() {
  local code=0
  scripts/host.sh staging || code=$?
  # setup.sh ends with a reload of sshd, which refuses connections for a moment.
  until_ok 10 server true
  return $code
}
deploy() { scripts/deploy.sh staging "$@" 2>&1 | tee "$work/out.log" | sed 's/^/      /'; }
answers() { curl --silent --max-time 2 --output /dev/null --write-out '%{http_code}' "$1" || true; }
is_ready() { [ "$(answers "http://10.0.1.15:$1/readyz")" = 204 ]; }
digest_of() { skopeo inspect --tls-verify=false --format '{{.Digest}}' "docker://10.0.1.2:5000/fantasma:$1"; }
# runs PORT VERSION
runs() {
  [ "$(server podman inspect --format '{{.ImageDigest}}' "fantasma-$1")" = "$(digest_of "$2")" ] || die "copy $1 does not run $2"
}

# load SECONDS: 40 requests a second read the database, and 200 do not. The first is below the limit
# of one address, which all of them share.
load() {
  load_ends=$((SECONDS + $1))
  local rate path
  load_jobs=()
  for load in 40:v1/seasons 200:.well-known/openid-configuration; do
    rate=${load%%:*} path=${load#*:}
    oha -z "$1s" -w -q "$rate" -c 8 --no-tui --output-format json "http://127.0.0.1:8080/$path" > "$work/load-$rate.json" &
    load_jobs+=("$!")
  done
}
# Sets `sent`, `failed` and `slowest`.
load_result() {
  [ $SECONDS -lt $load_ends ] || die "the load ended before the deploy"
  wait "${load_jobs[@]}"
  read -r sent failed slowest < <(jq -rs '
    [.[] | (.statusCodeDistribution | to_entries[]), (.errorDistribution | to_entries[] | .key = "error")] as $answers
    | [($answers | map(.value) | add), ($answers | map(select(.key != "200").value) | add // 0), (map(.summary.slowest) | max * 1000 | round)]
    | @tsv' "$work"/load-*.json)
  jq -c '{codes: .statusCodeDistribution, errors: .errorDistribution}' "$work"/load-*.json | sed 's/^/      /'
}

settings() {
  cat <<ENV
FANTASMA_PRIVATE_ADDRESS=10.0.1.15
FANTASMA_PUBLIC_URL=http://localhost:8080
FANTASMA_DATABASE_URL=postgres://fantasma:$(jq --null-input --raw-output --arg password "$password" '$password | @uri')@10.0.1.2:5432/fantasma?sslmode=verify-full&sslrootcert=/etc/fantasma/database-ca.pem
FANTASMA_SMTP_URL=smtp://10.0.1.2:1025
FANTASMA_MAIL_FROM=Fantasma <noreply@example.test>
FANTASMA_KEY_ENCRYPTION_KEY=$key
$backups
ENV
  cat "$work/ca.pem"
}
key=$(openssl rand -base64 32)
backups=''

until_ok 120 server true
server cloud-init status --wait >/dev/null || true
login_methods() {
  { server -v -o LogLevel=DEBUG1 -o PubkeyAuthentication=no -o BatchMode=yes true 2>&1 || true; } | sed -n '/.*that can continue: \([a-z,-]*\).*/{s//\1/p;q}'
}
methods_before=$(login_methods)

echo "== 1. just host, twice"
started=$SECONDS
settings | host | tee "$work/out.log" | sed 's/^/      /'
first=$((SECONDS - started))
snapshot() { server 'find /etc /usr/local /var/lib/dpkg/status -type f -printf "%p %C@ %m\n" | sort | sha256sum'; }
before=$(snapshot)
settings | host > "$work/out.log"
grep -q 'Nothing to change' "$work/out.log" || die "1. the second run changed something"
[ "$(snapshot)" = "$before" ] || die "1. the second run wrote a file"
pass "1. first run $first s; the second changed no file and no package"
[ "$(server stat --format %U:%a /etc/fantasma/env)" = root:600 ] || die "others can read the settings"
code=0
settings | grep -v SMTP | host > "$work/out.log" 2>&1 || code=$?
[ $code != 0 ] && grep -q 'have no FANTASMA_SMTP_URL' "$work/out.log" || die "settings without SMTP were taken"
[ "$(snapshot)" = "$before" ] || die "incomplete settings changed the server"

echo "== the first deploy: $OLD"
deploy $OLD
runs 8080 $OLD
runs 8081 $OLD

echo "== 2. an upgrade under load"
load 120
started=$SECONDS
deploy 0.2.0
took=$((SECONDS - started))
load_result
runs 8080 0.2.0
runs 8081 0.2.0
[[ $(server podman exec fantasma-8080 fantasma --version) = "fantasma "* ]] || die "the page's podman exec does not work"
[ "$failed" = 0 ] || die "2. $failed of $sent requests failed"
pass "2. upgrade in $took s: $sent requests, 0 failed, slowest $slowest ms"

(
  cd "$work"
  # shellcheck source=scripts/sign-in.sh
  source "$root/scripts/sign-in.sh"
  sign_in_to_fantasma
  curl --json '{"client_name": "Test", "redirect_uris": ["com.example.app:/signed-in"], "application_type": "native", "grant_types": ["authorization_code", "refresh_token"]}' \
    http://localhost:8080/oauth/register > app
  sign_in "$(jq -r .client_id app)" com.example.app:/signed-in > tokens
)

echo "== 3. an image that is never ready"
load 130
code=0
started=$SECONDS
deploy 0.3.0 || code=$?
took=$((SECONDS - started))
load_result
[ $code != 0 ] || die "3. the deploy succeeded"
runs 8081 0.2.0
[ "$failed" = 0 ] || die "3. $failed of $sent requests failed"
pass "3. stopped after $took s with exit code $code; copy 8081 kept 0.2.0; $sent requests, 0 failed"

echo "== 4. an image without a signature"
mv "$signed" "$signed.not"
connections=$(wc -l < "$work/ssh.log")
code=0
deploy 0.2.0 || code=$?
mv "$signed.not" "$signed"
[ $code != 0 ] || die "4. the deploy succeeded"
[ "$(wc -l < "$work/ssh.log")" = "$connections" ] || die "4. the server was contacted"
pass "4. exit code $code, and no connection to the server"

echo "== 5. back to $OLD"
code=0
deploy $OLD || code=$?
[ $code != 0 ] || die "5. $OLD migrated a newer database"
runs 8081 0.2.0
load 120
deploy $OLD --no-migrate
load_result
runs 8080 $OLD
runs 8081 $OLD
[ "$failed" = 0 ] || die "5. $failed of $sent requests failed"
pass "5. $OLD refuses to migrate the newer database, and runs on it with --no-migrate; $sent requests, 0 failed"

echo "== 2 again, without the drain"
drop_in=/etc/containers/systemd/fantasma@.container.d
server "mkdir $drop_in && printf '[Container]\nEnvironment=FANTASMA_DRAIN_SECONDS=0\n' > $drop_in/drain.conf && systemctl daemon-reload"
deploy 0.2.0
load 90
deploy 0.2.0
load_result
[ "$failed" != 0 ] || die "2. without the drain nothing failed either, so this test would not see a failure"
pass "2. the same deploy with FANTASMA_DRAIN_SECONDS=0: $failed of $sent requests failed, slowest $slowest ms"
server "mv $drop_in /root/ && systemctl daemon-reload"
deploy 0.2.0

echo "== 6. forged addresses"
# 2000 requests, each with an address of its own.
for i in {1..2000}; do
  [ "$i" = 1 ] || echo next
  printf 'url = http://127.0.0.1:8080/v1/seasons\noutput = /dev/null\nwrite-out = "%%{http_code}\\n"\nsilent\nheader = "X-Forwarded-For: 198.18.%d.%d"\n' $((i / 250)) $((i % 250))
done > "$work/forged"
curl --config "$work/forged" > "$work/forged.codes"
allowed=$(grep -c '^200$' "$work/forged.codes")
limited=$(grep -c '^429$' "$work/forged.codes") || die "6. none of 2000 requests with forged addresses was limited"
other=$(curl --silent --interface 127.0.0.2 --output /dev/null --write-out '%{http_code}' http://127.0.0.1:8080/v1/seasons)
[ "$other" = 200 ] || die "6. another address got $other"
pass "6. 2000 requests with 2000 forged addresses: $allowed answered, $limited refused with 429; another real address got 200"

echo "== 7. a reboot"
boot=$(server cat /proc/sys/kernel/random/boot_id)
started=$SECONDS
server systemctl reboot || true
rebooted() { local now; now=$(server cat /proc/sys/kernel/random/boot_id) && [ "$now" != "$boot" ]; }
until_ok 180 rebooted
until_ok 60 is_ready 8080
until_ok 60 is_ready 8081
runs 8080 0.2.0
runs 8081 0.2.0
until_ok 30 curl --fail http://127.0.0.1:8080/readyz
pass "7. both copies answer $((SECONDS - started)) s after the reboot began"

echo "== 8. a lost key"
key=$(openssl rand -base64 32)
server systemctl stop fantasma@8080 fantasma@8081
server "fantasma-psql --command 'TRUNCATE signing_keys'"
settings | host | sed 's/^/      /'
deploy 0.2.0
bearer() { curl --silent --output /dev/null --write-out '%{http_code}' --oauth2-bearer "$1" http://localhost:8080/v1/leagues; }
old_token=$(bearer "$(jq -r .access_token "$work/tokens")")
new_token=$(bearer "$(curl --silent --data grant_type=refresh_token --data "client_id=$(jq -r .client_id "$work/app")" \
  --data "refresh_token=$(jq -r .refresh_token "$work/tokens")" http://localhost:8080/oauth/token | jq -er .access_token)")
[ "$old_token $new_token" = "401 200" ] || die "8. the old token got $old_token and the new one $new_token"
pass "8. the server started with a new key; the app's old token got 401, and the one it refreshed got 200"

echo "== 9. what the public side reaches"
listening=$(server "ss --listening --tcp --numeric --no-header | awk '{print \$4}' | grep -E ':(8080|8081)\$' | sort | paste -sd ' '")
[ "$listening" = "10.0.1.15:8080 10.0.1.15:8081" ] || die "9. listening on $listening"
for port in 28080 28081; do
  [ "$(answers "http://127.0.0.1:$port/readyz")" = 000 ] || die "9. the public side reached port ${port#2}"
done
methods=$(login_methods)
[ "$methods" = publickey ] || die "9. ssh offers $methods"
[[ $methods_before = *password* ]] || die "9. ssh offered no password before either: $methods_before"
pass "9. 8080 and 8081 listen on 10.0.1.15 only, and the public side gets no answer; ssh took '$methods_before' before and takes '$methods' now"

[ "$(server apt-config dump Unattended-Upgrade::Automatic-Reboot-Time)" = 'Unattended-Upgrade::Automatic-Reboot-Time "04:30";' ]
server systemctl is-enabled --quiet apt-daily-upgrade.timer
# --- From here on, the server makes backups. The real timer must not start one in the middle of a case.
timer() {
  server "mkdir -p /run/systemd/system/fantasma-backup.timer.d && cat > /run/systemd/system/fantasma-backup.timer.d/test.conf &&
    systemctl daemon-reload && systemctl try-restart fantasma-backup.timer" <<< $'[Timer]\nOnCalendar=\nOnCalendar='"$1"
}
timer 2100-01-01
check=http://10.0.1.2:8000/ping/11111111-2222-3333-4444-555555555555
backup_settings() {
  cat <<ENV
FANTASMA_BACKUP_RECIPIENT=$(age-keygen -y "$work/private.key")
FANTASMA_BACKUP_BUCKET_URL=${1:-http://10.0.1.2:7070/backups}
FANTASMA_BACKUP_REGION=fr-par
FANTASMA_BACKUP_ACCESS_KEY=server
FANTASMA_BACKUP_SECRET_KEY=${2:-server-secret}
FANTASMA_BACKUP_CHECK_URL=${3:-$check}
ENV
}
stored() { find "$work/s3/backups" -name '*.age' | wc -l; }
messages() { sed -n 's/^GET //p' "$work/haproxy.log"; }
sql() { psql "postgres://fantasma@10.0.1.2/${2:-fantasma}?sslmode=verify-full&sslrootcert=$work/ca.pem" --no-psqlrc --quiet --tuples-only --no-align --set ON_ERROR_STOP=1 --command "$1"; }
# begin [frozen]: starts a backup. A frozen one stops in the middle of the dump, until `thaw`.
begin() {
  heard=$(messages | wc -l)
  had=$(stored)
  if [ "${1:-}" = frozen ]; then
    server 'systemctl start --no-block fantasma-backup && until pkill --signal STOP --exact age; do sleep 0.02; done'
    until_ok 30 in_the_middle
  else
    server systemctl start --no-block fantasma-backup
  fi
}
in_the_middle() { [ "$(sql "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'pg_dump' AND query LIKE 'COPY %'")" = 1 ]; }
thaw() { server pkill --signal "${1:-CONT}" --exact age; }
at_rest() { [[ $(server systemctl show --property ActiveState --value fantasma-backup) = @(inactive|failed) ]]; }
# ended CASE good|failed|skipped TEXT: what the bucket got, what Healthchecks heard, what the journal says, and what is left.
ended() {
  local message='' new=0
  until_ok 60 at_rest
  server journalctl --unit fantasma-backup --invocation 0 --output cat > "$work/out.log"
  grep -v -e '^Starting' -e '^Finished' "$work/out.log" | sed 's/^/      /'
  case $2 in
    good) message=/ping/11111111-2222-3333-4444-555555555555 new=1 ;;
    failed) message=/ping/11111111-2222-3333-4444-555555555555/fail ;;
  esac
  [ "$(messages | tail -n "+$((heard + 1))")" = "$message" ] || die "$1. Healthchecks heard: $(messages | tail -n "+$((heard + 1))")"
  [ $(($(stored) - had)) = $new ] || die "$1. the bucket has $(($(stored) - had)) new files"
  grep -q "$3" "$work/out.log" || die "$1. the journal does not say: $3"
  local left
  # On a full disk Podman cannot forget a container that has ended. The next backup replaces it.
  left=$(server 'ls -A /var/cache/fantasma-backup; podman ps --filter name=fantasma-backup --noheading')
  [ -z "$left" ] || die "$1. this is left: $left"
}

echo "== 10. just host with backups"
before=$(snapshot)
refused() {
  code=0
  settings | host > "$work/out.log" 2>&1 || code=$?
  [ $code != 0 ] && grep -q "$1" "$work/out.log" || die "10. these settings were taken: $1"
  [ "$(snapshot)" = "$before" ] || die "10. refused settings changed the server"
}
backups=$(backup_settings | grep -v SECRET_KEY)
refused 'but no FANTASMA_BACKUP_SECRET_KEY. Fill in all of them or none'
backups=$(backup_settings; cat "$work/private.key")
refused 'the private key of the backups'
backups=$(backup_settings | sed 's/age1/age1pq1/')
refused 'not a public key from'
# What every process on the server shows to the others, from here to the end.
server 'touch /run/watching; nohup sh -c "while [ -e /run/watching ]; do cat /proc/[0-9]*/cmdline 2>/dev/null | tr \\\\0 \\\\n; done | sort -u > /root/arguments" >/dev/null 2>&1 &'
backups=$(backup_settings)
settings | host | sed 's/^/      /'
before=$(snapshot)
settings | host > "$work/out.log"
grep -q 'Nothing to change' "$work/out.log" || die "10. the second run changed something"
[ "$(snapshot)" = "$before" ] || die "10. the second run wrote a file"
[ "$(server stat --format %U:%a /etc/fantasma/backup)" = root:600 ] || die "10. others can read the keys of the backups"
pass "10. half of the settings, a private key and a key that Debian's age does not know are refused; the second run changed nothing"

echo "== 11. a backup by the timer"
{
  echo "SET drain.leagues = 20; SET drain.scored = 8; SET drain.competitions = 1;"
  echo "SET drain.rules = '{\"schema_version\": 1, \"fantavoto\": \"vote\"}';"
  cat crates/api/tests/drain.sql
  # A dump of this does not fit in the buffers between pg_dump and age.
  echo "CREATE TABLE noise AS SELECT uuidv4() AS a, uuidv4() AS b FROM generate_series(1, 400000);"
} > "$work/leagues.sql"
psql "postgres://fantasma@10.0.1.2/fantasma?sslmode=verify-full&sslrootcert=$work/ca.pem" --no-psqlrc --quiet --set ON_ERROR_STOP=1 --file "$work/leagues.sql" > "$work/last.log"
# The number of rows of each table, and a hash of what is in them.
contents() {
  sql "SELECT format('SELECT %L, count(*), md5(string_agg(t::text, chr(10) ORDER BY t::text)) FROM %I.%I t;', tablename, schemaname, tablename)
    FROM pg_tables WHERE schemaname NOT IN ('pg_catalog', 'information_schema') ORDER BY tablename" "$1" > "$work/contents.sql"
  sql "$(cat "$work/contents.sql")" "$1"
}
contents fantasma > "$work/contents.before"
heard=$(messages | wc -l)
had=$(stored)
timer "$(server "date --date '5 seconds' '+%F %T'")"
arrived() { [ "$(messages | wc -l)" -gt "$heard" ]; }
until_ok 60 arrived
timer 2100-01-01
ended 11 good '^Backup sent: fantasma-.*B)*\. The dump took [0-9]* s and the upload [0-9]* s\.$'
contents fantasma > "$work/contents.after"
cmp "$work/contents.before" "$work/contents.after" || die "11. the database changed during the backup, so this case proves nothing"
file=$(find "$work/s3/backups" -name '*.age')
age --decrypt --identity "$work/private.key" --output "$work/dump" "$file"
sql 'CREATE DATABASE restored'
pg_restore --exit-on-error --dbname "postgres://fantasma@10.0.1.2/restored?sslmode=verify-full&sslrootcert=$work/ca.pem" "$work/dump"
contents restored > "$work/contents.restored"
cmp "$work/contents.before" "$work/contents.restored" || die "11. the restored database is different"
tables=$(wc -l < "$work/contents.before")
rows=$(awk -F '|' '{ rows += $2 } END { print rows }' "$work/contents.before")
[ "$(sql 'SELECT count(*) FROM leagues' restored)" -ge 20 ] || die "11. the leagues are missing"
pass "11. the timer sent $(stat --format %s "$file") bytes; the private key opens them, and all $tables tables have the same $rows rows after a restore"

echo "== 12. what the server has"
private=$(grep AGE-SECRET-KEY "$work/private.key")
found=$(server 'grep --recursive --files-with-matches --fixed-strings --file - /etc /root /home /tmp /run/fantasma* /usr/local /var --exclude-dir overlay' <<< "$private") || true
[ -z "$found" ] || die "12. the private key is in $found"
found=$(server 'grep --recursive --files-with-matches --binary-files text PGDMP /etc /root /tmp /var --exclude-dir overlay') || true
[ -z "$found" ] || die "12. an unencrypted dump is in $found"
[ "$(server 'journalctl --output export | grep --text --count PGDMP')" = 0 ] || die "12. an unencrypted dump is in the journal"
begin frozen
[ "$(server 'podman inspect --format "{{.Config.Env}}" fantasma-backup | grep -c PGPASSWORD')" = 1 ] || die "12. this is not the backup's container"
[ "$(server 'podman inspect fantasma-backup | grep -c -e KEY -e SMTP')" = 0 ] || die "12. the backup's container has a key of Fantasma"
thaw
ended 12 good 'Backup sent'
for copy in 8080 8081; do
  [ "$(server "podman inspect fantasma-$copy | grep -c FANTASMA_KEY_ENCRYPTION_KEY")" != 0 ] || die "12. this does not show the settings of copy $copy"
  [ "$(server "podman inspect fantasma-$copy | grep -c FANTASMA_BACKUP")" = 0 ] || die "12. copy $copy has the keys of the backups"
done
pass "12. no private key and no unencrypted dump on the disk or in the journal; Fantasma and the backup do not have each other's keys"

echo "== 13. a thief with the server's keys"
stolen() { server "sed -n 's/^FANTASMA_BACKUP_$1=//p' /etc/fantasma/backup"; }
access=$(stolen ACCESS_KEY) secret=$(stolen SECRET_KEY)
thief() { AWS_ACCESS_KEY_ID=$access AWS_SECRET_ACCESS_KEY=$secret aws s3api "$@"; }
name=$(basename "$file")
version=$(owner list-object-versions --bucket backups --prefix "$name" --query 'Versions[0].VersionId' --output text)
soon=$(date --utc --date '1 minute' +%FT%TZ)
denied() {
  code=0
  "$@" > "$work/last.log" 2>&1 || code=$?
  [ $code != 0 ] && grep -q AccessDenied "$work/last.log" || die "13. not denied: $*: $(cat "$work/last.log")"
}
denied thief get-object --bucket backups --key "$name" "$work/stolen"
denied thief get-object --bucket backups --key "$name" --version-id "$version" "$work/stolen"
denied thief list-objects-v2 --bucket backups
denied thief list-object-versions --bucket backups
denied thief delete-object --bucket backups --key "$name"
denied thief delete-object --bucket backups --key "$name" --version-id "$version"
denied thief delete-object --bucket backups --key "$name" --version-id "$version" --bypass-governance-retention
denied thief put-object-retention --bucket backups --key "$name" --version-id "$version" --retention "Mode=COMPLIANCE,RetainUntilDate=$soon"
denied thief put-object-lock-configuration --bucket backups --object-lock-configuration '{"ObjectLockEnabled": "Enabled"}'
denied thief put-bucket-versioning --bucket backups --versioning-configuration Status=Suspended
denied thief delete-bucket-policy --bucket backups
denied thief delete-bucket --bucket backups
denied owner delete-object --bucket backups --key "$name" --version-id "$version"
denied owner put-object-retention --bucket backups --key "$name" --version-id "$version" --retention "Mode=COMPLIANCE,RetainUntilDate=$soon"
# A new file with the old name hides the old one, and does not replace it.
thief put-object --bucket backups --key "$name" --body "$work/ca.pem" > "$work/last.log"
owner get-object --bucket backups --key "$name" --version-id "$version" "$work/kept" > "$work/last.log"
age --decrypt --identity "$work/private.key" "$work/kept" | cmp - "$work/dump" || die "13. the old backup is damaged"
pass "13. the thief cannot read, list, delete or unlock; the owner cannot delete a locked backup either; one that was written over still opens"

echo "== 14. a deploy during a slow backup"
begin frozen
load 120
started=$SECONDS
deploy 0.2.0 &
deploying=$!
until_ok 30 grep -q 'A backup or another deploy is running on this server. Waiting up to 10 minutes' "$work/out.log"
sleep 10
[ "$(wc -l < "$work/out.log")" = "$(grep -n 'Waiting up to' "$work/out.log" | cut -d: -f1)" ] || die "14. the deploy did not wait"
thaw
wait $deploying
took=$((SECONDS - started))
load_result
[ "$failed" = 0 ] || die "14. $failed of $sent requests failed"
ended 14 good 'Backup sent'
server "podman image exists \$(sed -n 's/^POSTGRES=//p' /usr/local/lib/fantasma/backup.sh)" || die "14. the deploy deleted the image of the backups"
pass "14. the deploy waited for the backup and took $took s; $sent requests, 0 failed"

echo "== 15. a backup during a deploy"
heard=$(messages | wc -l)
had=$(stored)
server flock /run/fantasma-deploy.lock systemctl start fantasma-backup
ended 15 skipped 'A deploy is running, so this backup is skipped'
pass "15. the backup skipped its turn and sent no message"

echo "== 16. backups that fail"
begin frozen
[ "$(sql "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = 'pg_dump'")" = t ]
thaw
ended 16 failed 'pg_dump or age stopped with an error'
pass "16. pg_dump stops in the middle: no file, and a message"

begin frozen
thaw KILL
ended 16 failed 'pg_dump or age stopped with an error'
pass "16. age stops in the middle: no file, and a message"

# All but 8 MB. The last part is written, because fallocate gives up before the disk is full.
server 'fallocate --length $(($(stat --file-system --format "%f * %S" /) - 300 * 1024 * 1024)) /var/full
  cat /dev/zero 2>/dev/null >> /var/full; truncate --size -8M /var/full; sync'
begin
ended 16 failed 'no space left on device'
server rm /var/full
pass "16. the disk is full: no file, and a message"

kill -STOP $storage
begin
uploading() { server pgrep --exact curl; }
until_ok 30 uploading
kill -KILL $storage
ended 16 failed 'the storage could not be reached'
ROOT_ACCESS_KEY=owner ROOT_SECRET_KEY=owner-secret versitygw --port 10.0.1.2:7070 --region fr-par --iam-dir "$work/s3-users" \
  posix --versioning-dir "$work/s3-versions" "$work/s3" >> "$work/s3.log" 2>&1 &
until_ok 20 owner head-bucket --bucket backups
pass "16. the storage disappears during the upload: no file, and a message"

with() {
  backups=$(backup_settings "$@")
  settings | host > "$work/out.log"
}
with '' wrong-secret
begin
ended 16 failed 'the storage answered 403 (SignatureDoesNotMatch)\.'
pass "16. the storage refuses the key: no file, and a message"

with http://10.0.1.2:8000/moved
begin
ended 16 failed 'the storage answered 301\.'
pass "16. the storage sends the upload elsewhere: no file, and a message"

with
server 'mkdir -p /run/systemd/system/fantasma-backup.service.d && printf "[Service]\nTimeoutStartSec=8\n" > /run/systemd/system/fantasma-backup.service.d/test.conf && systemctl daemon-reload'
sql 'BEGIN; LOCK TABLE noise; SELECT pg_sleep(20)' > "$work/last.log" &
locking=$!
begin
ended 16 failed 'timed out'
server flock --nonblock /run/fantasma-deploy.lock true || die "16. the lock is still held"
wait $locking
server 'rm -r /run/systemd/system/fantasma-backup.service.d && systemctl daemon-reload'
pass "16. a backup that hangs is stopped: no file, a message, and the next deploy does not wait"

sql 'ALTER TABLE _sqlx_migrations RENAME TO hidden'
begin
ended 16 failed "Fantasma's tables could not be read"
sql 'ALTER TABLE hidden RENAME TO _sqlx_migrations'
pass "16. a database without Fantasma's tables: no file, and a message"

with '' '' http://10.0.1.2:9/ping
had=$(stored)
server systemctl start fantasma-backup
until_ok 60 at_rest
[ $(($(stored) - had)) = 1 ] && [ "$(server systemctl show --property Result --value fantasma-backup)" = success ] ||
  die "16. a message that got lost made a good backup fail"
server journalctl --unit fantasma-backup --invocation 0 --output cat | grep -q 'Healthchecks did not get the message' || die "16. the journal does not say that the message got lost"
pass "16. Healthchecks does not answer: the backup is good, and the journal says that the message got lost"

echo "== 17. what others on the server can read"
with
begin
ended 17 good 'Backup sent'
server 'rm /run/watching; while pgrep --exact sort > /dev/null; do sleep 0.1; done; cat /root/arguments' > "$work/arguments"
for seen in pg_dump --aws-sigv4 --recipient --max-time; do
  grep -q -e "$seen" "$work/arguments" || die "17. this did not see the arguments with $seen"
done
server journalctl --output export > "$work/journal"
encoded=$(jq --null-input --raw-output --arg password "$password" '$password | @uri')
for secret in "$password" "$encoded" server-secret wrong-secret "$key" "${check##*/}"; do
  ! grep -q --text --fixed-strings -e "$secret" "$work/arguments" || die "17. an argument has a secret: $secret"
  ! grep -q --text --fixed-strings -e "$secret" "$work/journal" || die "17. the journal has a secret: $secret"
done
pass "17. no password, key or address of the check in the arguments of the processes ($(wc -l < "$work/arguments") different ones seen), or in the journal"

echo "== 18. backups on and off"
server 'rm -r /run/systemd/system/fantasma-backup.timer.d && systemctl daemon-reload && systemctl restart fantasma-backup.timer'
until_ok 60 at_rest
next=$(server 'date --date "$(systemctl show --property NextElapseUSecRealtime --value fantasma-backup.timer)" +%s; date +%s' | paste -sd ' ')
[ $((${next% *} % 3600)) = 0 ] && [ $((${next% *} - ${next#* })) -le 3600 ] || die "18. the next backup is at $next"
server systemctl is-enabled --quiet fantasma-backup.timer
backups=''
settings | host | tee "$work/out.log" | sed 's/^/      /'
grep -q 'This server makes no backups' "$work/out.log" || die "18. it does not say that there are no backups"
[ "$(server 'systemctl is-active fantasma-backup.timer; systemctl is-enabled fantasma-backup.timer; ls /etc/fantasma' | paste -sd ' ')" = "inactive disabled database-ca.pem env" ] || die "18. the backups are still on"
pass "18. the next backup was at the full hour; without its settings the server stops making them and forgets the keys"

echo "All of it works."
