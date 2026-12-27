# Start on UpCloud

This page takes you from nothing to your first sign-in on [UpCloud](https://upcloud.com), in Frankfurt. `just infra` creates the server, the database and the load balancer. [Run two copies](operate.md) explains how to use them.

It costs about €21.30 a month, or €26 with 22% VAT. These are the prices of December 2026. The server and the database are most of it, and you pay for them from step 6.

## Before you create anything

1. **Buy a domain**, but not from UpCloud, so that a problem with one company does not take the other away. You pay for it once a year. Fantasma needs a name below it, such as `app.example.com`. [You cannot change that name later](server.md#the-address).

   If the domain has CAA records, add one that allows `sectigo.com`. Without it UpCloud gets no certificate.

2. **Prepare your laptop**, for free. You need what [Run two copies](operate.md#what-you-need) lists for it, a password manager and an SSH key. Make a key with `ssh-keygen -t ed25519` if you have none.

3. **Choose who manages the DNS records**, for example [Hetzner](https://www.hetzner.com/dns/), for free. You add one record there in step 7.

4. **Open an account at [Scaleway](https://www.scaleway.com)**. It costs about €0.50 a month.
   - Create a private bucket in Paris. It keeps a file that says what exists on UpCloud. The file is encrypted on your laptop first, because it holds the password of the database.
   - Create an API key that can read, write and delete the objects of that bucket.
   - Set up email for your domain. [Any email service](server.md#email) works too.

5. **Open an account at UpCloud**. Use the exact details of your company and turn on two-factor authentication. Pay in at least €10, which UpCloud uses for your first bills. The free trial is not enough, because it blocks email. Then create a subaccount for this command only, and an API token for it.

Now make a note in your password manager with these lines:

```sh,by-hand
export UPCLOUD_TOKEN='the token of UpCloud'
export AWS_ACCESS_KEY_ID='the access key of Scaleway'
export AWS_SECRET_ACCESS_KEY='the secret key of Scaleway'
export FANTASMA_STATE_BUCKET='the name of the bucket'
export FANTASMA_STATE_PASSPHRASE='a new password of 16 characters or more'
export FANTASMA_SSH_KEY='the line in ~/.ssh/id_ed25519.pub'
export FANTASMA_HOSTNAME_PROD='app.example.com'
```

The two names with `AWS` are right. Scaleway's storage uses the same names as Amazon's.

Keep the passphrase. Without it Fantasma keeps running, but this command can no longer change or delete anything.

## Create the server

Run the commands in the repository, inside `nix develop`. Load the note once in each terminal. `pass show fantasma-upcloud` stands for the command of your password manager that prints it.

```sh,by-hand
eval "$(pass show fantasma-upcloud)"
```

6. **Create everything.** The billing starts here: €6.00 a month for the server, €14.80 for the database, and nothing for the load balancer.

   ```sh,by-hand
   just infra prod
   ```

   You see the list of what it will create. Nothing exists until you write `yes`. At the end it prints the address of the server, in a line for the file that starts your shell, and one DNS record.

7. **Add the DNS record**, for free. It is a `CNAME`, from your name to the load balancer. Wait a few minutes and run the same command again:

   ```sh,by-hand
   just infra prod
   ```

   Now it adds the certificate. Write `yes` again. It waits, and says `https://app.example.com has its certificate.` If it prints the DNS record again, your laptop does not see the record yet. Wait and repeat.

8. **Put Fantasma on it**, for free. This command prints the lines of the settings that come from UpCloud:

   ```sh,by-hand
   just infra prod settings
   ```

   **It shows the password of the database.** Do not run it while you share your screen. Copy the lines into the note that [Set up the server](operate.md#set-up-the-server) asks for, and follow that list to the end. The first time, `ssh` asks if you trust the server. Your first sign-in is there.

9. **Turn on the backups.** Follow [Back up to another company](backup.md). It uses the same account at Scaleway, with another project. Read there when you can invite people.

## Rehearse on a second server

Staging is a copy of everything, separate from prod. It costs about €0.70 a day. Add `FANTASMA_HOSTNAME_STAGING` to the note with another name, such as `staging.example.com`. Follow steps 6 to 8 with `staging` instead of `prod`. On the same day, delete it:

```sh,by-hand
just infra staging destroy
```

It lists what it will delete and waits for `yes`. Then remove the DNS record. Look at the UpCloud control panel to see that nothing is left.

`just infra prod destroy` does not exist, and UpCloud refuses to delete the database of prod.

## Change something later

Edit the files in [`deploy/tofu/`](https://github.com/cortomuso/fantasma/tree/main/deploy/tofu) and run `just infra prod`. Read the list before you write `yes`. A line that says `must be replaced` deletes that thing and creates a new one.

UpCloud maintains the database and the load balancer in the night between Tuesday and Wednesday, from 03:00 UTC. Fantasma can stop answering for a few minutes.

## When something is wrong

| You see | What to do |
| --- | --- |
| `Set … first` | Load the note, or add the missing line to it. |
| `decryption failed` | The passphrase is not the one that you used the first time. |
| `Error acquiring the state lock` | Another run is open, or one was interrupted. If you are sure that none is running, delete the file that ends in `.tflock` in the bucket. |
| `There is no certificate after five minutes` | Look at the DNS record and at the CAA records of the domain. UpCloud tries again by itself. |
| The command stopped in the middle | Run it again. It continues from there. |
