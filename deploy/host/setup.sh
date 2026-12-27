#!/usr/bin/env bash
# Runs on the server, sent by scripts/host.sh. Reads the settings on stdin, in the form of env.example.
set -euo pipefail
cd "$(dirname "$0")"

fail() { echo "$1" >&2; exit 1; }

note=$(tr -d '\r')
settings=$(sed '/^-----BEGIN/,/^-----END/d' <<< "$note")
certificate=$(sed -n '/^-----BEGIN CERTIFICATE-----/,/^-----END CERTIFICATE-----/p' <<< "$note")

[[ $note != *AGE-SECRET-KEY-* ]] ||
  fail "The settings contain the private key of the backups, which must never be on a server. Nothing was changed."

setting() { sed -n "s/^$1=//p" <<< "$settings"; }
with=() without=()
for name in $(sed -n 's/^\(FANTASMA_[A-Z_]*\)=.*/\1/p' env.example); do
  value=$(setting "$name")
  if [[ $name != FANTASMA_BACKUP_* ]]; then
    [ -n "$value" ] || fail "The settings have no $name. Nothing was changed."
  elif [ -z "$value" ]; then
    without+=("$name")
  elif [[ $value = *[[:space:]\"\\]* ]]; then
    fail "$name has a space or a quote in it. Nothing was changed."
  else
    with+=("$name")
  fi
done
[ ${#with[@]} = 0 ] || [ ${#without[@]} = 0 ] ||
  fail "The settings have some of the FANTASMA_BACKUP_ lines, but no ${without[*]}. Fill in all of them or none. Nothing was changed."
# A post-quantum key, which starts with age1pq1, needs a newer age than Debian's.
[ ${#with[@]} = 0 ] || [[ $(setting FANTASMA_BACKUP_RECIPIENT) =~ ^age1[a-z0-9]{58}$ ]] ||
  fail "FANTASMA_BACKUP_RECIPIENT is not a public key from \`age-keygen -pq=false\`. Nothing was changed."
# The copies of Fantasma read all of /etc/fantasma/env, so the keys of the backups are in another file.
backup=$(sed -n '/^FANTASMA_BACKUP_/p' <<< "$settings")
settings=$(sed '/^FANTASMA_BACKUP_/d' <<< "$settings")
openssl x509 -noout <<< "$certificate" 2>/dev/null ||
  fail "The settings do not end with the certificate of the database's authority. Nothing was changed."
address=$(setting FANTASMA_PRIVATE_ADDRESS)
[[ $(ip -oneline address) = *" $address/"* ]] ||
  fail "FANTASMA_PRIVATE_ADDRESS is $address, and this server does not have that address. Nothing was changed."

changes=0
changed() {
  echo "Changed: $1"
  changes=$((changes + 1))
}

# put MODE PATH CONTENT
put() {
  local new
  new=$(mktemp /etc/fantasma/.new.XXXXXX)
  printf '%s\n' "$3" > "$new"
  chmod "$1" "$new"
  if cmp --silent "$new" "$2" && [ "$(stat --format %a "$2")" = "$1" ]; then
    rm "$new"
  else
    mv "$new" "$2"
    changed "$2"
  fi
}

missing=()
for package in podman curl postgresql-client age unattended-upgrades; do
  [[ $(dpkg-query --show --showformat '${Status}' "$package" 2>/dev/null) = *" installed" ]] || missing+=("$package")
done
if [ ${#missing[@]} -gt 0 ]; then
  echo "Installing ${missing[*]}. This takes a minute."
  export DEBIAN_FRONTEND=noninteractive
  # A new server may still run its own first update.
  apt=(apt-get --option DPkg::Lock::Timeout=300 --option Dpkg::Use-Pty=0 --quiet=2)
  said=$({ "${apt[@]}" update && "${apt[@]}" --yes --no-install-recommends install "${missing[@]}"; } 2>&1) || fail "$said"
  changed "installed ${missing[*]}"
fi

mkdir -p /etc/fantasma /etc/containers/systemd /usr/local/lib/fantasma
rm -f /etc/fantasma/.new.*
put 600 /etc/fantasma/env "$settings"
put 644 /etc/fantasma/database-ca.pem "$certificate"
put 644 /etc/containers/systemd/fantasma@.container "$(sed "s/@PRIVATE_ADDRESS@/$address/" fantasma@.container)"
put 644 /usr/local/lib/fantasma/database.sh "$(cat database.sh)"
put 755 /usr/local/bin/fantasma-psql "$(cat psql.sh)"
put 755 /usr/local/lib/fantasma/backup.sh "$(cat backup.sh)"
put 644 /etc/systemd/system/fantasma-backup.service "$(cat fantasma-backup.service)"
put 644 /etc/systemd/system/fantasma-backup.timer "$(cat fantasma-backup.timer)"
for port in 8080 8081; do
  copy=/etc/containers/systemd/fantasma@$port.container
  [ -L "$copy" ] || { ln -s fantasma@.container "$copy"; changed "$copy"; }
done
put 644 /etc/apt/apt.conf.d/52fantasma "$(cat apt.conf)"
put 644 /etc/ssh/sshd_config.d/10-fantasma.conf "$(cat sshd.conf)"

systemctl daemon-reload
sshd -t
systemctl reload ssh

if [ ${#with[@]} -gt 0 ]; then
  put 600 /etc/fantasma/backup "$backup"
  postgres=$(sed -n 's/^POSTGRES=//p' backup.sh)
  if ! podman image exists "$postgres"; then
    podman pull --quiet "$postgres" >/dev/null || fail "The server could not get the image of PostgreSQL, which makes the backups."
    changed "got the image of PostgreSQL"
  fi
  # Each deploy deletes the images without a name.
  podman tag "$postgres" localhost/fantasma-backup
  if ! systemctl is-active --quiet fantasma-backup.timer; then
    systemctl enable --quiet --now fantasma-backup.timer
    changed "a backup runs every hour"
  fi
else
  if [ -e /etc/fantasma/backup ]; then
    systemctl disable --quiet --now fantasma-backup.timer
    rm /etc/fantasma/backup
    changed "the backups are turned off"
  fi
  echo "This server makes no backups. To turn them on, fill in the FANTASMA_BACKUP_ lines of the settings."
fi

if [ $changes = 0 ]; then
  echo "Nothing to change. The server is set up."
else
  echo "The server is set up. Copies that already run keep their old settings until the next \`just deploy\`."
fi
