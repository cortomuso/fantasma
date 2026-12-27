#!/usr/bin/env bash
# infra.sh prod|staging [settings|destroy]: creates the servers on UpCloud or changes them, after it shows the plan and asks.
# `settings` prints the lines of the settings note that UpCloud decides, with the password of the database.
# `destroy` deletes everything, on staging only.
set -euo pipefail

env=${1:-} action=${2:-apply}
case "$env $action" in
  "prod apply" | "staging apply" | "prod settings" | "staging settings" | "staging destroy") ;;
  "prod destroy") echo "This command never deletes prod." >&2; exit 2 ;;
  *) echo "Usage: just infra prod|staging [settings], or just infra staging destroy" >&2; exit 2 ;;
esac

hostname=FANTASMA_HOSTNAME_${env^^}
missing=()
for name in UPCLOUD_TOKEN AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY FANTASMA_STATE_BUCKET FANTASMA_STATE_PASSPHRASE FANTASMA_SSH_KEY "$hostname"; do
  [ -n "${!name:-}" ] || missing+=("$name")
done
[ ${#missing[@]} = 0 ] || { echo "Set ${missing[*]} first. docs/src/upcloud.md says what they are." >&2; exit 2; }
hostname=${!hostname}

export TF_VAR_env=$env TF_VAR_hostname=$hostname TF_VAR_ssh_key=$FANTASMA_SSH_KEY TF_VAR_certificate=false
export TF_VAR_bucket=$FANTASMA_STATE_BUCKET TF_VAR_passphrase=$FANTASMA_STATE_PASSPHRASE
tofu() { command tofu -chdir=deploy/tofu "$@"; }

tofu init -reconfigure -input=false >/dev/null
state=$(tofu show -json)
from_state() { jq --raw-output "$1" <<< "$state"; }

if [ "$action" = settings ]; then
  url=$(from_state '.values.outputs.database_url.value // empty')
  [ -n "$url" ] || { echo "There is no $env yet. Run just infra $env first." >&2; exit 1; }
  authority=$(curl --fail --silent --show-error --config - https://api.upcloud.com/1.3/database/certificate <<< "header = \"Authorization: Bearer $UPCLOUD_TOKEN\"" |
    jq --exit-status --raw-output .certificate)
  echo "FANTASMA_PRIVATE_ADDRESS=$(from_state .values.outputs.private_address.value)"
  echo "FANTASMA_PUBLIC_URL=https://$hostname"
  echo "FANTASMA_DATABASE_URL=$url"
  echo "$authority"
  exit
fi

if [ "$action" = destroy ]; then
  tofu destroy
  exit
fi

balancer=$(from_state '.values.outputs.balancer.value // empty')
has_certificate=$(from_state '[.values.root_module.resources[]?.type] | any(. == "upcloud_loadbalancer_dynamic_certificate_bundle")')
target=$(dig +short CNAME "$hostname") || echo "The DNS did not answer, so this run cannot see the record of $hostname." >&2
if [ "$has_certificate" = true ] || { [ -n "$balancer" ] && [ "${target%.}" = "${balancer%.}" ]; }; then
  TF_VAR_certificate=true
fi

tofu apply

echo
echo "In the file that starts your shell, have this line:"
echo "  export FANTASMA_SSH_${env^^}=$(tofu output -raw ssh)"
echo
if [ $TF_VAR_certificate = false ]; then
  echo "At the company that manages your domain, add this record:"
  echo "  $hostname  CNAME  $(tofu output -raw balancer)"
  echo "Wait a few minutes, then run just infra $env again. It gets the certificate."
  exit
fi

echo "Waiting for the certificate of $hostname."
for _ in {1..60}; do
  if curl --silent --max-time 5 --output /dev/null "https://$hostname/"; then
    echo "https://$hostname has its certificate."
    exit
  fi
  sleep 5
done
echo "There is no certificate after five minutes. UpCloud keeps trying. Run just infra $env again later, and read docs/src/upcloud.md if it still fails." >&2
exit 1
