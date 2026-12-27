# Write an app

Fantasma keeps fantacalcio leagues: their members, rules, teams, lineups and results. A person has one account, and every app they allow works on the same leagues. Fantasma holds no votes and no match statistics. An app or a publisher computes each player's score for a matchday, the *fantavoto*, and sends it. Fantasma then scores the leagues.

There is no public Fantasma server, so you work against one of your own.

## See an app work

[`example/`](https://github.com/cortomuso/fantasma/blob/main/example/README.md) is a small web app to copy, under the MIT licence. It signs a person in, shows their team and submits a lineup. To try it, install [Nix](https://nixos.org/download/) and Docker, then run:

```sh,by-hand
git clone https://github.com/cortomuso/fantasma
cd fantasma
nix develop --command just example serve
```

It prints the address of the app and the address where its emails arrive. The players are invented.

## Connect your app

1. [Start a server on your computer](server.md#try-it-on-your-computer).
2. [Register your app and sign a person in](sign-in.md). You get an access token.
3. Call the API with the token.

There is an SDK for [TypeScript](https://github.com/cortomuso/fantasma/blob/main/sdk/typescript/README.md), for [Kotlin](https://github.com/cortomuso/fantasma/blob/main/sdk/kotlin/README.md) and for [Swift](https://github.com/cortomuso/fantasma/blob/main/sdk/swift/README.md). The TypeScript package is not on npm yet, and the [example's README](https://github.com/cortomuso/fantasma/blob/main/example/README.md#run-it-against-your-server) says how to build it. For any other language, use the [API reference](api.md) or generate a client from the `/openapi.json` of your server.

The rest of this page uses TypeScript, from the example's [`app.ts`](https://github.com/cortomuso/fantasma/blob/main/example/app.ts). Here `server` is the address of the server, and `accessToken` is the function that returns the token:

```ts
{{#include ../../example/app.ts:configure}}
```

The registry has the seasons, clubs, players and matchdays, and is the same for every league. You can read it without a token. [One request](api.md#get-v1seasonsidplayers) gives every player of a season with club and role, for an auction or a lineup screen.

## Show a team and submit a lineup

A league plays one season at a time. In each season a member has a team, and a team has a roster and a lineup for each matchday. This code finds the person's team in `league`, its roster and its lineup for the next matchday. The button submits a new lineup:

```ts
{{#include ../../example/app.ts:lineup}}
```

A lineup can change until the first kick-off of its matchday. The rules of the league decide who sees it before then.

A new server has no league. The example's `createDemo` function makes one, with a season, a team and its players.

To see what changed in a league since your last call, use [the list of its changes](api.md#get-v1leaguesleague_idchanges). It costs one request.

## Say what went wrong

An error of the API has a JSON body with a `title`, and often a `detail` to show to the person. After a 429, wait for the seconds in `Retry-After`. After a 401, get a new token or sign the person in again:

```ts
{{#include ../../example/app.ts:explain}}
```

## Publish fantavoti

A publisher sends fantavoti, and any league can follow it. You need a token with the scopes `leagues:read`, `leagues:write` and `fantavoti:write`, and a league that you own with a team of at least three players, such as the example's demo league. These commands need `curl` and [`jq`](https://jqlang.org/download/).

1. Set the address of your server. Put your token in `TOKEN` in the same way.

   ```sh,server
   SERVER=http://localhost:8080
   ```

2. Create the publisher. Do this once, because a publisher cannot be removed and an account can have 10.

   ```sh,publisher
   PUBLISHER=$(curl --silent --oauth2-bearer "$TOKEN" \
     --json '{"name": "My fantavoti"}' \
     "$SERVER/v1/publishers" | jq --raw-output .id)
   ```

3. Make your league follow it. This takes the first league in your list and its first season.

   ```sh,follow
   LEAGUE=$(curl --silent --oauth2-bearer "$TOKEN" \
     "$SERVER/v1/leagues" | jq --raw-output '.leagues[0].id')
   LEAGUE_SEASON=$(curl --silent --oauth2-bearer "$TOKEN" \
     "$SERVER/v1/leagues/$LEAGUE/seasons" | jq --raw-output '.seasons[0].id')
   SEASON=$(curl --silent --oauth2-bearer "$TOKEN" \
     "$SERVER/v1/leagues/$LEAGUE/seasons" | jq --raw-output '.seasons[0].season_id')
   curl --request PUT --oauth2-bearer "$TOKEN" \
     --json "{\"publisher_id\": \"$PUBLISHER\"}" \
     "$SERVER/v1/leagues/$LEAGUE/seasons/$LEAGUE_SEASON/publisher"
   ```

4. Choose a matchday that has started, and read the formulas that the leagues need for it. A league's rules contain its formula, and each formula wants its own fantavoti.

   ```sh,formulas
   MATCHDAY=2
   FORMULA=$(curl --silent --oauth2-bearer "$TOKEN" \
     "$SERVER/v1/publishers/$PUBLISHER/formulas?season_id=$SEASON&matchday=$MATCHDAY" |
     jq '.formulas[0].formula')
   echo "$FORMULA"
   ```

5. Compute each fantavoto with the formula and send them all. They are whole hundredths, so `650` is 6.5. This sends invented numbers for three players of a team. A real publisher sends every player who has a vote.

   ```sh,fantavoti
   TEAMS="$SERVER/v1/leagues/$LEAGUE/seasons/$LEAGUE_SEASON/teams"
   TEAM=$(curl --silent --oauth2-bearer "$TOKEN" "$TEAMS" | jq --raw-output '.teams[0].id')
   PLAYERS=$(curl --silent --oauth2-bearer "$TOKEN" "$TEAMS/$TEAM" | jq '[.roster[].player_id]')
   jq --null-input --argjson formula "$FORMULA" --argjson players "$PLAYERS" '{
     formula: $formula,
     final: true,
     fantavoti: [
       {player_id: $players[0], fantavoto: 650},
       {player_id: $players[1], fantavoto: 1000},
       {player_id: $players[2], fantavoto: 475}
     ]
   }' | curl --request PUT --oauth2-bearer "$TOKEN" --json @- \
     "$SERVER/v1/publishers/$PUBLISHER/seasons/$SEASON/matchdays/$MATCHDAY/fantavoti"
   ```

6. Read the results of the league. After a moment their `status` is `scored`.

   ```sh,results
   curl --oauth2-bearer "$TOKEN" \
     "$SERVER/v1/leagues/$LEAGUE/seasons/$LEAGUE_SEASON/matchdays/$MATCHDAY/results"
   ```

Fantasma refuses fantavoti before the first kick-off of the matchday, for a player who is in no squad of the season, and for a formula that is not exactly the one it gave you.

While matches are played, send `"final": false`. The first set with `"final": true` scores the matchday. A later final set is a correction, and an admin of each league decides whether to apply it.
