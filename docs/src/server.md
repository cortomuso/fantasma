# Run a server

You need a computer with [Docker](https://docs.docker.com/get-started/get-docker/) and its Compose plugin. One file starts Fantasma and its Postgres database. First try it on your computer, then run it on a machine that others can reach. For a server that stays online during an upgrade, [run two copies](operate.md).

## Try it on your computer

1. Make a new directory. Save [`compose.yaml`](compose.yaml) in it and open a terminal there. The commands on this page all run in that directory.
2. Write the settings and start. The last setting is a new random key.

   ```sh,start
   cat > .env <<EOF
   COMPOSE_PROFILES=trial
   FANTASMA_PUBLIC_URL=http://localhost:8080
   FANTASMA_SMTP_URL=smtp://mailpit:1025
   FANTASMA_MAIL_FROM=Fantasma <noreply@localhost>
   FANTASMA_KEY_ENCRYPTION_KEY=$(head -c 32 /dev/urandom | base64)
   EOF
   docker compose up --detach
   ```

3. Ask the server if it is ready. It answers `204`.

   ```sh,ready
   curl --silent --retry 10 --retry-all-errors --write-out '%{http_code}\n' http://localhost:8080/readyz
   ```

4. Open <http://localhost:8080/account> and type any email address. The email goes nowhere and arrives at <http://localhost:8025>. Open its link to sign in.
5. [Load the season](#load-the-season). Without it a league has no players.

To stop the server and delete its data, run `docker compose down --volumes`.

## Run it for others

You need a machine with a public address, a domain and an account with an email service.

1. In the DNS of your domain, point a name such as `fantasma.example.com` to the machine. Open the ports 80 and 443 in its firewall.
2. Save `compose.yaml` in a new directory on the machine, and write the settings and the key as in the trial, but do not start it yet.
3. Change these lines in `.env`:

   ```ini
   COMPOSE_PROFILES=production
   FANTASMA_PUBLIC_URL=https://fantasma.example.com
   FANTASMA_SMTP_URL=smtps://user:password@smtp.example.com
   FANTASMA_MAIL_FROM=Fantasma <noreply@example.com>
   ```

4. Start with `docker compose up --detach`, then open `https://fantasma.example.com/account` and sign in with your own email address.

[Copy the key](#back-up) to another place before anyone uses the server.

### The address

Choose `FANTASMA_PUBLIC_URL` once. Apps store it, and a passkey works only on the domain where it was made. It is an address with no path, and it must be `https` unless it is `localhost`.

### TLS

The `production` profile starts Caddy, which gets a certificate for the domain, renews it, and sends `http` to `https`. It needs the ports 80 and 443 for itself.

To use a proxy you already have, leave `COMPOSE_PROFILES` empty and send its requests to `127.0.0.1:8080`. The proxy must add the caller's address to `X-Forwarded-For`. `FANTASMA_TRUSTED_PROXY_HOPS` in `compose.yaml` is how many proxies do so in a row, which is `1` here. If the number is too low, all callers share one limit and get 429 answers. If it is too high, a caller can invent an address and escape the limits.

### Email

A person's first sign-in is a link in an email, so a server that cannot send email has no users.

- With `smtps://` the connection is encrypted from the start.
- For a service that starts without encryption and then switches, usually on port 587, write `smtp://user:password@smtp.example.com:587?tls=required`.
- In the user and the password, write `%40` for `@`, `%3A` for `:` and `%2F` for `/`.
- `FANTASMA_MAIL_FROM` must be an address that the service lets you send from.

If no email arrives, read `docker compose logs fantasma`.

## Load the season

Clubs, players and matchdays come from Wikidata and Italian Wikipedia. Load them in this order. The first command can take a few minutes:

```sh,by-hand
docker compose exec fantasma fantasma import wikidata --season 2026-27
docker compose exec fantasma fantasma import itwiki --season 2026-27
docker compose exec fantasma fantasma import itwiki-calendar --season 2026-27
```

Repeat all three through the season, once a day for example. They update what changed: players who move, and the date and time of each match once it is announced. A lineup closes at the first kick-off, so a wrong time closes it at the wrong moment.

## Register an app

Apps can [register themselves](sign-in.md#register-the-app). An app that you register shows its name on the page with the Allow button. This command registers a web app and prints its `client_id`:

```sh,create-client
docker compose exec fantasma fantasma create-client --name "My app" --redirect-uri http://127.0.0.1:5173/
```

For an app that runs on its own server and can keep a secret, add `--confidential`. The secret is printed once. For a phone or desktop app, add `--native`. Its redirect address can then use [a scheme of its own](sign-in.md#what-to-put-in-the-registration).

## Back up

You need two things to restore a server, and you must keep them apart.

- **The key** is `FANTASMA_KEY_ENCRYPTION_KEY` in `.env`. It seals the keys that sign the tokens, and it never changes. Copy it once, for example to a password manager. Fantasma does not start on a database that was made with another key.
- **The database** has everything else. This command writes it to `fantasma.dump`:

  ```sh,backup
  docker compose exec -T postgres pg_dump -U fantasma --format custom fantasma > fantasma.dump
  ```

Run the backup every day and copy the file to another machine. It has the email address of every user, so store it encrypted.

To restore, put the file and the `.env` with the same key next to `compose.yaml`. **This replaces the whole database with the backup.**

```sh,restore
docker compose up --detach --wait postgres
docker compose stop fantasma
docker compose exec -T postgres pg_restore -U fantasma --dbname postgres --clean --if-exists --create < fantasma.dump
docker compose up --detach
```

Restore a backup on your own computer once, before you need it.

## Upgrade

1. Read the [changelog](https://github.com/cortomuso/fantasma/blob/main/CHANGELOG.md).
2. [Back up](#back-up).
3. Get the new version and start it. The server updates its database, and does not answer for some seconds.

   ```sh,by-hand
   docker compose pull
   docker compose up --detach
   ```

To choose the version, add a line such as `FANTASMA_VERSION=0.2.0` to `.env`. Without it you get the latest one.

### Go back to an older version

An older version does not start on a database that a newer one has updated. To go back, set `FANTASMA_VERSION` to the older version and [restore](#back-up) the backup you made before the upgrade. What happened since then is lost.

**Never run version 0.1.0 on a database into which a league was imported from another server.** That version does not know imported leagues, and could give one to a person who has no right to it. Turning off `FANTASMA_MIGRATE` lets it start on such a database, so do not do that.

## Check the image

Released images are signed, and have a list of the software in them. To check where one was built, install the [GitHub CLI](https://cli.github.com), sign in with `gh auth login`, and run:

```sh,by-hand
gh attestation verify oci://ghcr.io/cortomuso/fantasma:latest --repo cortomuso/fantasma
```

## When it does not start

Run `docker compose logs fantasma`. The last line has the reason.

| The log says | What to do |
| --- | --- |
| `a sealed signing key failed to open` | Put back the key that the database was made with. |
| `was previously applied but is missing in the resolved migrations` | The database is from a newer version. Start that version, or restore a backup. |

`docker compose exec fantasma fantasma serve --help` lists the other settings. To use one, add it under `environment` in `compose.yaml`.

## The Compose file

```yaml
{{#include compose.yaml}}
```
