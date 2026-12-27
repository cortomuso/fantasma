# Fantasma example

A web page that signs in with Fantasma, shows your leagues and submits a lineup. It is there to copy, under the [MIT licence](LICENSE). It has no framework and no bundler.

- [`signin.ts`](signin.ts) signs in with OAuth and PKCE.
- [`app.ts`](app.ts) calls the API and says what went wrong when a call fails.

## Try it

At the root of this repository, with [Nix](https://nixos.org/download/) and Docker, run `nix develop --command just example serve`. It starts a server with invented players, and prints the address of the app and the address where its emails arrive.

## Run it against your server

1. Register the app on the server. The command prints its `client_id`.

   ```sh
   fantasma create-client --name Example --redirect-uri http://127.0.0.1:5173/
   ```

2. Put the server's address and the `client_id` in [`config.ts`](config.ts).
3. Install and start. The SDK is not on npm yet, so [`pack.sh`](../sdk/typescript/pack.sh) builds it. It needs Node.js 22 and the tools of `nix develop .#example`.

   ```sh
   npm ci
   npm install --no-save "$(../sdk/typescript/pack.sh .)"
   npm start
   ```

4. Open <http://127.0.0.1:5173>. The address must be the registered one, so `localhost` does not work.

## Where the token goes

The access token stays in the page's memory and lasts 15 minutes. The app asks for no refresh token, because a web page has no safe place to keep one. When the token ends, the next click takes you to Fantasma for another and back. The click itself is not repeated. After a reload you press the sign-in button again. Fantasma asks nothing while you are signed in there.

Sign out makes the app forget the token. You stay signed in to Fantasma, so the app links to the page that ends that too.
