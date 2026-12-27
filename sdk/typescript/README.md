# Fantasma for TypeScript

The league API of a Fantasma server, for browsers and Node, with types and no dependencies. The code is generated. The API of a server is at its `/openapi.json`.

The SDK is under the [MIT licence](https://github.com/cortomuso/fantasma/blob/main/sdk/LICENSE), so an app that uses it keeps its own licence. The server is under the AGPL-3.0.

## Add the package

```sh
npm install --save-exact @cortomuso/fantasma
```

It is an ES module. The oldest version it is tested on is Node 22. In TypeScript, a Node project whose `lib` leaves out `dom` needs `skipLibCheck`.

The SDK has the version of the server it was made with. It works with that server and newer ones, so take the version of the oldest server your app talks to.

## Give it a token

Sign in with an OAuth library. It gives you an access token, which lasts 15 minutes, and a refresh token.

**Never run two refreshes at once.** Each refresh replaces the refresh token, and a server that sees an old one signs the app out. This function makes every request wait for the same refresh:

```ts
import { Configuration } from '@cortomuso/fantasma'

let token = ''
let expiry = 0
let running: Promise<string> | undefined

async function refresh(): Promise<string> {
  // Refresh with your OAuth library here.
  const fresh = { token: 'ACCESS_TOKEN', lifetime: 900 }
  token = fresh.token
  expiry = Date.now() + fresh.lifetime * 1000
  return token
}

async function accessToken(): Promise<string> {
  if (Date.now() < expiry - 60_000) return token
  running ??= refresh().finally(() => { running = undefined })
  return running
}

const configuration = new Configuration({ basePath: 'https://fantasma.example', accessToken })
```

Make one `Configuration` for the whole app. Two tabs, or two processes, do not share `running`. If they share a refresh token, they also need a lock around the refresh, in which they first read the newest token. Browsers have `navigator.locks`.

## Make a call

```ts
import { LeaguesApi } from '@cortomuso/fantasma'

const api = new LeaguesApi(configuration)
const page = await api.listLeagues()
for (const league of page.leagues) {
  console.log(league.name, league.role, league.createdAt.toLocaleDateString())
}
```

`PublishersApi` and `RegistryApi` have the other calls. Dates are `Date` objects, so they are cut to milliseconds.

**Keep a `default` in every `switch`.** A newer server can send a role, a change or a competition format that your version does not know. The types claim to be complete, so the compiler does not warn you.

```ts
const { changes } = await api.listLeagueChanges({ leagueId: page.leagues[0].id, after: 0 })
for (const change of changes) {
  switch (change.type) {
    case 'matchday.scored':
      console.log('matchday', change.matchday, 'is scored')
      break
    default:
      // Not a change this app shows, or one it does not know.
  }
}
```

An unknown value arrives as the server sent it: its names are in `snake_case` and its dates are strings.

## Read an error

```ts
import { ResponseError } from '@cortomuso/fantasma'
import type { Problem } from '@cortomuso/fantasma'

try {
  await api.readLeague({ leagueId: crypto.randomUUID() })
} catch (error) {
  if (!(error instanceof ResponseError)) throw error
  const problem = await error.response.json().catch(() => undefined) as Problem | undefined
  console.log(error.response.status, problem?.title, problem?.detail)
}
```

When no answer came, the error is a `FetchError`.

## Page through a list

Pass the `next` of a page as `after`. The last page has no `next`.

```ts
import type { LeagueView } from '@cortomuso/fantasma'

const leagues: LeagueView[] = []
let after: string | undefined
do {
  const page = await api.listLeagues({ after })
  leagues.push(...page.leagues)
  after = page.next ?? undefined
} while (after)
console.log(leagues.length)
```

In `RegistryApi.listPlayers`, pass the `id` of the last player instead.

## Use it in a web page

A page of any origin can call the league API and the token endpoint. There is nothing to set on the server.

- Leave `credentials` out of the `Configuration`. The league API takes the token, never a cookie, and a browser refuses the answer to a request with `credentials: 'include'`.
- Add no request headers. The server accepts `Authorization`, `Content-Type` and `If-None-Match` from a page.
- Of the headers outside the browser's basic ones, a page can read only `ETag`. After a 429 it cannot read `Retry-After`, so wait and slow down by yourself.
- Register the app as a public client before you ship it. A page cannot call `/oauth/register`.
