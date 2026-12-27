# Back up to another company

[A server with two copies](operate.md) can send an encrypted copy of its database to another company every hour. This page turns that on. You need about half an hour, once.

**The steps to restore are not here yet. They come next. Do not invite anybody before you have them and have tried them.**

Backups are optional. Without the settings on this page the server works and makes none.

## What is copied

The server copies the whole database: accounts, leagues, lineups, results and registered apps. If the server and the database disappear, you lose what happened since the last copy, which is about an hour.

| | |
| --- | --- |
| When | At every full hour. If a deploy is running, that backup is skipped. |
| How | `pg_dump` reads the database, and [`age`](https://age-encryption.org) encrypts it before it is written to the disk. |
| Where | A bucket at [Scaleway](https://www.scaleway.com) in Paris, in a project of its own. Another storage works if it speaks the language of Amazon's S3 and has object lock. |
| How long | Nobody can delete a copy for 30 days, not even you. It is gone after about 33 days. |

The settings of the server are not in the copy. They stay in the note in your password manager. A restore needs `FANTASMA_KEY_ENCRYPTION_KEY` from there, or [a new key](operate.md#when-the-key-is-lost-or-stolen).

## What each key opens

| Key | Where it is | What it does |
| --- | --- | --- |
| The private key, `AGE-SECRET-KEY-…` | In your password manager and on paper. Never on the server. | It opens every backup. **If you lose it, no backup can be opened, by anybody.** |
| The public key, `age1…` | On the server | It encrypts. It opens nothing. |
| The server's key at Scaleway | On the server | It adds files to the bucket. It cannot read, list or delete them, or change their lock. |
| Your login at Scaleway | In your password manager, with two factors | It reads the files, which stay encrypted. It cannot delete one before its 30 days. |

A thief on the server can read the live database, but no old backup. The thief can add false files to the bucket. The true ones stay there.

## Set it up

You need a [Scaleway](https://www.scaleway.com) account with two factors, and its command-line program with your login. Open a terminal with the programs of this page, and log in:

```sh,by-hand
nix shell nixpkgs#age nixpkgs#awscli2 nixpkgs#jq nixpkgs#scaleway-cli
scw login
```

Run all the steps in the same terminal.

1. **Make the pair of keys.** This prints both. Without `-pq=false` you get a newer kind of key, which the server cannot use.

   ```sh,by-hand
   age-keygen -pq=false
   ```

   Put the line that starts with `AGE-SECRET-KEY-` in your password manager, in a note of its own, and write it on paper. Do not put it in the note with the settings of the server. `just host` refuses it there. Keep the public key for step 6.

2. **Create the project and the server's key.** The server becomes an application, which is Scaleway's name for a user that is not a person.

   ```sh,by-hand
   PROJECT=$(scw account project create name=fantasma-backups -o json | jq -r .id)
   SERVER=$(scw iam application create name=fantasma-backups -o json | jq -r .id)
   scw iam policy create name=fantasma-backups application-id=$SERVER \
     rules.0.project-ids.0=$PROJECT rules.0.permission-set-names.0=ObjectStorageObjectsWrite
   scw iam api-key create application-id=$SERVER default-project-id=$PROJECT
   ```

   The last command prints the access key and the secret key of the server. The secret is shown once. Put both in the note with the settings of the server.

3. **Get a key for yourself that works in that project.** It stops working after a day. You need it for the next steps only.

   ```sh,by-hand
   ME=$(scw iam api-key get $(scw config get access-key) -o json | jq -r .user_id)
   MINE=$(scw iam api-key create user-id=$ME default-project-id=$PROJECT expires-at=+1d -o json)
   export AWS_ACCESS_KEY_ID=$(jq -r .access_key <<< "$MINE")
   export AWS_SECRET_ACCESS_KEY=$(jq -r .secret_key <<< "$MINE")
   export AWS_REGION=fr-par AWS_ENDPOINT_URL=https://s3.fr-par.scw.cloud
   ```

4. **Create the bucket with a lock of 1 day.** Choose a name that nobody else at Scaleway has. Begin with 1 day, because a mistake with 30 days stays for 30 days.

   ```sh,by-hand
   BUCKET=choose-a-name
   aws s3api create-bucket --bucket $BUCKET --object-lock-enabled-for-bucket
   aws s3api put-object-lock-configuration --bucket $BUCKET --object-lock-configuration \
     '{"ObjectLockEnabled": "Enabled", "Rule": {"DefaultRetention": {"Mode": "COMPLIANCE", "Days": 1}}}'
   aws s3api put-bucket-lifecycle-configuration --bucket $BUCKET --lifecycle-configuration \
     '{"Rules": [{"ID": "old-backups", "Status": "Enabled", "Filter": {"Prefix": ""},
       "Expiration": {"Days": 31}, "NoncurrentVersionExpiration": {"NoncurrentDays": 1}}]}'
   ```

   The last command deletes each backup after its lock has ended.

5. **Let the server add files and do nothing else.** The permission of step 2 alone would let it change the locks. This rule takes that away. What it does not name is refused.

   ```sh,by-hand
   aws s3api put-bucket-policy --bucket $BUCKET --policy '{"Version": "2023-04-17", "Statement": [
     {"Sid": "server", "Effect": "Allow", "Principal": {"SCW": "application_id:'$SERVER'"},
      "Action": "s3:PutObject", "Resource": "'$BUCKET'/*"},
     {"Sid": "owner", "Effect": "Allow", "Principal": {"SCW": "user_id:'$ME'"},
      "Action": "s3:*", "Resource": ["'$BUCKET'", "'$BUCKET'/*"]}]}'
   ```

6. **Create the alarm.** Open an account at [Healthchecks](https://healthchecks.io), which is free. Add a check with the name `backup`, a period of 1 hour and a grace time of 1 hour. Copy its ping address.

7. **Fill in the six `FANTASMA_BACKUP_` lines** in the note with the settings of the server. [`deploy/host/env.example`](https://github.com/cortomuso/fantasma/blob/main/deploy/host/env.example) shows them. The address of the bucket is `https://`, the name of the bucket, and `.s3.fr-par.scw.cloud`. The region is `fr-par`. Then send the note, and make the first backup now:

   ```sh,by-hand
   pass show fantasma-prod | just host prod
   ssh $FANTASMA_SSH_PROD systemctl start fantasma-backup
   ```

   With only some of the six lines, `just host` stops and changes nothing.

## Check it once

Do this before you trust the backups. In the same terminal:

1. **Look at the file and at its lock.** The date is one day from now.

   ```sh,by-hand
   FILE=$(aws s3api list-objects-v2 --bucket $BUCKET --query 'Contents[-1].Key' --output text)
   aws s3api get-object-retention --bucket $BUCKET --key $FILE
   ```

2. **Open it with the private key.** Paste the key when the command waits, press Enter, and then Ctrl-D. You see `PGDMP`, which is how a dump begins.

   ```sh,by-hand
   aws s3api get-object --bucket $BUCKET --key $FILE backup.age
   age --decrypt --identity - backup.age | head -c 5
   rm backup.age
   ```

3. **Try to be the thief.** Use the two keys of the server. Each command must answer `AccessDenied`.

   ```sh,by-hand
   VERSION=$(aws s3api list-object-versions --bucket $BUCKET --prefix $FILE --query 'Versions[0].VersionId' --output text)
   export AWS_ACCESS_KEY_ID='the access key of the server'
   export AWS_SECRET_ACCESS_KEY='the secret key of the server'
   aws s3api get-object --bucket $BUCKET --key $FILE stolen.age
   aws s3api delete-object --bucket $BUCKET --key $FILE --version-id $VERSION
   aws s3api put-object-retention --bucket $BUCKET --key $FILE --version-id $VERSION \
     --retention "Mode=COMPLIANCE,RetainUntilDate=$(date -u +%Y-%m-%dT23:59:59Z)"
   aws s3api put-object-lock-configuration --bucket $BUCKET --object-lock-configuration '{"ObjectLockEnabled": "Enabled"}'
   ```

4. **Change the lock to 30 days.** Repeat the three `export` lines of step 3 above that begin with `AWS`, to be yourself again. Then:

   ```sh,by-hand
   aws s3api put-object-lock-configuration --bucket $BUCKET --object-lock-configuration \
     '{"ObjectLockEnabled": "Enabled", "Rule": {"DefaultRetention": {"Mode": "COMPLIANCE", "Days": 30}}}'
   ```

   It counts for new backups. **From now on you cannot delete a backup early, and you pay for each one until it is gone.** With 100 people that is less than €0.10 a month.

These commands follow Scaleway's pages about [object lock](https://www.scaleway.com/en/docs/object-storage/data-protection/object-lock/), [lifecycle rules](https://www.scaleway.com/en/docs/object-storage/storage-classes/lifecycle-rules/) and [bucket policies](https://www.scaleway.com/en/docs/object-storage/access-control/bucket-policy-examples/), and [the text of those pages on GitHub](https://github.com/scaleway/docs-content).

## What you see

Healthchecks gets a message after each backup, good or failed. You get an email when one fails, and when no message arrives for two hours. A server that is off cannot send a message, so that raises the alarm too. The messages say only that a backup was good or failed.

The server writes down how large each backup was and how long it took:

```sh,by-hand
ssh $FANTASMA_SSH_PROD journalctl --unit fantasma-backup --since -1d
```

| You see | What to do |
| --- | --- |
| `Backup sent: …` | Nothing. |
| `A deploy is running, so this backup is skipped` | Nothing. The next one comes within the hour. |
| `No backup was made: pg_dump or age stopped with an error` | Read the lines above it. The usual reasons are a full disk and a database that does not answer. |
| `No backup was made: Fantasma's tables could not be read` | The address of the database is wrong, the database does not answer, or nothing was deployed yet. |
| `No backup was made: the storage answered 403` | The access key, the secret key, the address of the bucket or the policy of step 5 is wrong. |
| `No backup was made: the storage could not be reached` | Look at the address of the bucket, and at [Scaleway's status](https://status.scaleway.com). |
| `Healthchecks did not get the message about this backup` | The line above says if the backup was good. If this stays, look at the ping address. |
| `start operation timed out` | A backup took more than 30 minutes and was stopped. |

A file larger than 5 GB does not fit in one upload, and the storage refuses it.

To turn the backups off, empty the six lines in the note and send it again. The files in the bucket stay until their time ends.
