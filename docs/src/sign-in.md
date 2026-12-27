# Sign people in

An app never sees a password. It sends the person to the Fantasma server in a browser, the person signs in there and presses **Allow**, and the app gets a token. This is OAuth 2.0 with OpenID Connect, so use an OAuth library for your language. Give it the address of the server, and it finds the endpoints at `/.well-known/openid-configuration`.

The commands on this page use a [server on your computer](server.md#try-it-on-your-computer). Put the address of another server in place of `http://localhost:8080`.

## Register the app

Register the app once on each server, from a terminal. A web page cannot do it.

For an app that runs in a web page:

```sh,register-web
curl --json '{
  "client_name": "My app",
  "redirect_uris": ["http://127.0.0.1:5173/"],
  "token_endpoint_auth_method": "none"
}' http://localhost:8080/oauth/register
```

For a phone app:

```sh,register-phone
curl --json '{
  "client_name": "My app",
  "redirect_uris": ["com.example.app:/signed-in"],
  "application_type": "native",
  "grant_types": ["authorization_code", "refresh_token"]
}' http://localhost:8080/oauth/register
```

Keep the whole answer. `client_id` identifies the app and is not a secret. `registration_access_token` lets you change or delete the registration, is a secret, and is shown only this once.

### What to put in the registration

- **`redirect_uris`** are the addresses where the person comes back. The app must later ask for exactly one of them. Each is an `https` address, or `http` with a loopback IP address such as `127.0.0.1`. `http://localhost` is refused. On a loopback address the port can differ.
- **`application_type`** is `native` for a phone or desktop app. Such an app can also use a scheme of its own. The scheme is a domain you own in reverse, such as `com.example.app`. Your phone's system opens your app when the browser goes to that address.
- **`token_endpoint_auth_method`** is `none` for an app that runs on the person's device, because it cannot keep a secret. For an app that runs on your server, leave it out and the answer has a `client_secret`. A `native` app is always `none`. You cannot switch later between an app with a secret and one without.
- **`grant_types`** needs `refresh_token` if the app must [stay signed in](#stay-signed-in).

Fantasma has not checked who you are. The page with the Allow button therefore shows the domain of the redirect address first, then the name you gave. An app that the operator of the server [registers](server.md#register-an-app) shows its name.

## Choose the scopes

Ask only for what the app needs. The person sees the list before they press Allow.

| Scope | The app can |
| --- | --- |
| `openid` | Know who signed in, by an id |
| `email` | See the person's email address |
| `leagues:read` | See leagues, teams and lineups |
| `leagues:write` | Create and change them |
| `fantavoti:write` | [Publish fantavoti](index.md#publish-fantavoti) |
| `offline_access` | [Stay signed in](#stay-signed-in) |

## Send the person to Fantasma

PKCE with `S256` is required, for apps with a secret too. The example does it with the `oauth4webapi` library, in [`signin.ts`](https://github.com/cortomuso/fantasma/blob/main/example/signin.ts):

```ts
{{#include ../../example/signin.ts:leave}}
```

Keep the verifier where a new tab can read it. A person who signs in by email opens the link in another tab, and comes back to your app there. If they open it in another browser or on another device, your app gets an answer it did not ask for. Refuse it and offer to sign in again.

In a phone app, open the address in the system browser. A web view inside the app does not share the person's sign-in with the browser.

## Take the answer

Fantasma sends the browser to your redirect address with `code`, `state` and `iss`. If the person pressed Deny, it has `error=access_denied` in place of `code`. A code works once and for one minute:

```ts
{{#include ../../example/signin.ts:finish}}
```

The access token lasts 15 minutes. Send it with each call, as `Authorization: Bearer <token>`.

## Stay signed in

A refresh token gets a new access token without asking the person. The app gets one only if both of these are true:

- It registered with `refresh_token` in `grant_types`.
- It asks for the `offline_access` scope.

**Without the grant, nothing fails.** The person is told that the app can stay connected, and the answer lists `offline_access` in its scopes, but it has no `refresh_token`. After 15 minutes the app must send the person to Fantasma again.

To add the grant to an app that lacks it, send the registration again with the `registration_access_token`. Then sign the person in again.

```sh,add-grant
curl --request PUT --oauth2-bearer "$REGISTRATION_TOKEN" --json '{
  "client_name": "My app",
  "redirect_uris": ["http://127.0.0.1:5173/"],
  "token_endpoint_auth_method": "none",
  "grant_types": ["authorization_code", "refresh_token"]
}' "http://localhost:8080/oauth/register/$CLIENT_ID"
```

An OAuth library sends the refresh for you. The request is:

```sh,refresh
curl http://localhost:8080/oauth/token \
  --data grant_type=refresh_token \
  --data client_id="$CLIENT_ID" \
  --data refresh_token="$REFRESH_TOKEN"
```

Each answer has a new refresh token, and the old one stops working. **Never run two refreshes at once.** A server that sees an old refresh token signs the app out. A refresh token ends after 30 days without use, and in any case after 365 days.

A web page has no safe place for a refresh token. The example asks for none and goes back to Fantasma for each access token. Fantasma asks nothing while the person is signed in there.

## Sign in from a script

A script cannot press Allow. For a command-line tool, register a `native` app with the redirect address `http://127.0.0.1/`, listen on a free port of `127.0.0.1`, and open the browser.

A test can send the forms itself. **The answer to Allow is a page with status 200, not a redirect.** A browser follows the page at once. A script must read the address of its link and request it. That second answer is the redirect to your app, with the code in its `Location` header. The answer to the button in the sign-in email works in the same way.

## When Fantasma says to wait

Fantasma counts requests by IP address. After five registrations it takes one every 10 minutes, and after five sign-in emails one every 6 minutes. Past a limit it answers 429, and `Retry-After` has the seconds to wait.
