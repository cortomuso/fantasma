# shellcheck shell=bash
# To source: signs in on the server at localhost:8080, whose mail Mailpit catches at localhost:8025.
# Keeps the cookies in the current directory.

# For a person at the terminal an error is an answer to read. Here it stops the run.
curl() { command curl --fail-with-body --silent --show-error "$@"; }

visit() { curl --cookie jar --cookie-jar jar --header 'Origin: http://localhost:8080' "$@"; }

# A person signs in to Fantasma by email.
sign_in_to_fantasma() {
  local mail link
  visit http://localhost:8080/auth/email --data email=someone@example.test >/dev/null
  mail=http://localhost:8025/api/v1/message/latest
  link=$(curl --retry 10 --retry-delay 1 --retry-all-errors "$mail" 2>/dev/null | jq -r .Text | grep -oE 'token=[A-Za-z0-9_-]+')
  visit http://localhost:8080/auth/email/verify --data "$link" >/dev/null
}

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
