#!/usr/bin/env bash
# Runs on the server, sent by scripts/host.sh. Reads the settings on stdin, in the form of env.example.
set -euo pipefail
cd "$(dirname "$0")"

fail() { echo "$1" >&2; exit 1; }

note=$(tr -d '\r')
settings=$(sed '/^-----BEGIN/,/^-----END/d' <<< "$note")
certificate=$(sed -n '/^-----BEGIN CERTIFICATE-----/,/^-----END CERTIFICATE-----/p' <<< "$note")

setting() { sed -n "s/^$1=//p" <<< "$settings"; }
for name in $(sed -n 's/^\(FANTASMA_[A-Z_]*\)=.*/\1/p' env.example); do
  [ -n "$(setting "$name")" ] || fail "The settings have no $name. Nothing was changed."
done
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
for package in podman curl postgresql-client unattended-upgrades; do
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

mkdir -p /etc/fantasma /etc/containers/systemd
rm -f /etc/fantasma/.new.*
put 600 /etc/fantasma/env "$settings"
put 644 /etc/fantasma/database-ca.pem "$certificate"
put 644 /etc/containers/systemd/fantasma@.container "$(sed "s/@PRIVATE_ADDRESS@/$address/" fantasma@.container)"
put 755 /usr/local/bin/fantasma-psql "$(cat psql.sh)"
for port in 8080 8081; do
  copy=/etc/containers/systemd/fantasma@$port.container
  [ -L "$copy" ] || { ln -s fantasma@.container "$copy"; changed "$copy"; }
done
put 644 /etc/apt/apt.conf.d/52fantasma "$(cat apt.conf)"
put 644 /etc/ssh/sshd_config.d/10-fantasma.conf "$(cat sshd.conf)"

systemctl daemon-reload
sshd -t
systemctl reload ssh

if [ $changes = 0 ]; then
  echo "Nothing to change. The server is set up."
else
  echo "The server is set up. Copies that already run keep their old settings until the next \`just deploy\`."
fi
