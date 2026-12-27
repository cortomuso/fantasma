# Run two copies

With [one Compose file](server.md) the server does not answer during an upgrade. This page sets up a server that stays online while you upgrade it. It runs two copies of Fantasma behind a load balancer, and replaces them one at a time. You do everything from your laptop with two commands: `just host` prepares the server, and `just deploy` puts a version on it.

Two copies on one server do not protect you when that server fails. [Back up to another company](backup.md) sends a copy of the database away every hour.

[Start on UpCloud](upcloud.md) creates all of this there with one command. With another provider, create it yourself.

## What you need

- **A server** with Debian 13, one core and 2 GB of memory. It needs an address on a private network, and you must be able to enter with `ssh root@…` and a key.
- **A PostgreSQL 18 database** on the private network. You need its address with the user and the password, and the certificate of the authority that signed its certificate.
- **A load balancer** with a public address, a certificate for your domain, and [these settings](#the-load-balancer).
- **An email service**, as for [any server](server.md#email).
- **On your laptop**, a copy of [the repository](https://github.com/cortomuso/fantasma), [Nix](https://nixos.org/download/) and the [GitHub CLI](https://cli.github.com), signed in with `gh auth login`. Run all the commands here in the repository, inside `nix develop`.

Let only the load balancer reach the ports 8080 and 8081. Close every port of the public address except 22.

### The load balancer

It sends requests to the ports 8080 and 8081 of the server's private address.

| Setting | Value |
| --- | --- |
| Health check | `http`, path `/readyz`, expected status `204` |
| Time between checks | 5 seconds |
| Checks to remove a copy, and to take it back | 2 and 2 |
| Time to wait for an answer | 15 seconds |
| Caller's address in `X-Forwarded-For` | on |

The deploy counts on these times. With slower checks, people see errors during a deploy.

## Set up the server

1. Copy the text of [`deploy/host/env.example`](https://github.com/cortomuso/fantasma/blob/main/deploy/host/env.example) to a note in your password manager and fill it in. This note is the only copy of the settings outside the server. [Choose the public address once](server.md#the-address), and make the key with `openssl rand -base64 32`. Leave the `FANTASMA_BACKUP_` lines empty for now. [Back up to another company](backup.md) fills them in later.
2. Tell your laptop where the server is. Add this line to the file that starts your shell, such as `~/.zshrc`. For a second server to rehearse on, set `FANTASMA_SSH_STAGING` and write `staging` instead of `prod` in every command.

   ```sh,by-hand
   export FANTASMA_SSH_PROD=root@203.0.113.10
   ```

3. Send the note to the server. `pass show fantasma-prod` stands for the command of your password manager that prints it.

   ```sh,by-hand
   pass show fantasma-prod | just host prod
   ```

   You see a line for each thing that changed. If you run it again, it says `Nothing to change. The server is set up.`

4. [Deploy](#deploy) a version, then open `/account` at your public address and sign in.
5. [Load the season](server.md#load-the-season). Here the commands start in another way:

   ```sh,by-hand
   ssh $FANTASMA_SSH_PROD podman exec fantasma-8080 fantasma import wikidata --season 2026-27
   ```

The server now accepts SSH keys only, and refuses passwords. It installs Debian's security updates by itself. When an update needs a restart, the server restarts at 04:30 on its own clock, which is usually UTC. Fantasma does not answer for about a minute, and then both copies start again.

## Deploy

Read the [changelog](https://github.com/cortomuso/fantasma/blob/main/CHANGELOG.md), then:

```sh,by-hand
just deploy prod 0.2.0
```

It takes about a minute and a half and says what it does:

1. It checks on your laptop that this repository built and signed the version.
2. The server gets the image and updates the database.
3. The copy on 8080 finishes its requests and is replaced. When it is ready and the load balancer uses it again, the copy on 8081 follows.

At the end you see `Done. Both copies run 0.2.0.`

If a step fails, the deploy stops there and says which copy still works. People keep getting answers from that copy. Correct the problem and run the command again, or [go back](#go-back-to-an-older-version).

## Go back to an older version

```sh,by-hand
just deploy prod 0.1.0 --no-migrate
```

`--no-migrate` leaves the database as the newer version made it. Without it, the older version refuses the database and nothing changes. Go back one release only. Each release works on the database of the next one, but not of later ones.

**Do not go back to 0.1.0 after a league was imported from another server.** [That version could give the league to the wrong person](server.md#go-back-to-an-older-version).

Going back does not repair wrong data. For that you need a backup of the database. [They exist](backup.md), and the steps to restore one come next.

## Change a password or another setting

Change the note first. Then send it, and deploy the version that already runs, so that both copies read it:

```sh,by-hand
pass show fantasma-prod | just host prod
just deploy prod 0.2.0
```

To see which version runs, use `ssh $FANTASMA_SSH_PROD podman exec fantasma-8080 fantasma --version`.

- **The email password.** Make the new one, change the note, and deploy. Delete the old one at the end, and no email is lost.
- **The database password.** The copies cannot open new connections from the moment you change it until each is replaced, so people can see errors for up to two minutes. Do it at a quiet hour, and prepare the note before.
- **The authority of the database's certificate.** Replace the certificate at the end of the note.
- **Your SSH key.** Add the new key to `/root/.ssh/authorized_keys` on the server and enter with it. Then remove the old one. This needs no deploy.
- **The key `FANTASMA_KEY_ENCRYPTION_KEY`.** Do not change it like the others, or the new copy does not start. Follow the next steps.

## When the key is lost or stolen

Fantasma does not start without the key that its database was made with. To give it a new one, you delete the keys that sign the tokens, which are sealed with the old one. Nobody loses an account or a league, and nobody has to sign in again. Apps get a 401 answer and ask for a new token by themselves. An app without a refresh token asks the person to sign in.

The server does not answer from the first command until the first copy starts again, during the last command.

1. Put a new key in the note. Make it with `openssl rand -base64 32`.
2. Stop both copies, and delete the signing keys.

   ```sh,by-hand
   ssh $FANTASMA_SSH_PROD systemctl stop fantasma@8080 fantasma@8081
   ssh $FANTASMA_SSH_PROD "fantasma-psql --command 'TRUNCATE signing_keys'"
   ```

3. Send the note, and deploy the version that you had.

   ```sh,by-hand
   pass show fantasma-prod | just host prod
   just deploy prod 0.2.0
   ```

## When something is wrong

| You see | What to do |
| --- | --- |
| `The signature of version … could not be verified` | Check the version number. Run `gh auth login`. If it still fails, do not deploy that version. |
| `Copy 8080 is not ready after 60 seconds` | Read the lines of the log below it. [These are the usual reasons](server.md#when-it-does-not-start). |
| `A backup or another deploy is running on this server` | Nothing. The deploy starts when the other one ends. After 10 minutes it gives up and changes nothing. If that happens, read `journalctl --unit fantasma-backup` on the server. |
| People get errors, and no deploy runs | Read the log with `ssh $FANTASMA_SSH_PROD journalctl --unit 'fantasma@*' --since -1h`. |
