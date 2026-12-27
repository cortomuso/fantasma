# Fantasma for Kotlin

The league API of a Fantasma server, for Android and the JVM, with `suspend` calls on OkHttp and kotlinx.serialization. The code is generated. The API of a server is at its `/openapi.json`.

The SDK is under the [MIT licence](https://github.com/cortomuso/fantasma/blob/main/sdk/LICENSE), so an app that uses it keeps its own licence. The server is under the AGPL-3.0.

## Add the package

In `build.gradle.kts`, add this line to `dependencies`:

```
implementation("io.github.cortomuso:fantasma:VERSION")
```

The SDK has the version of the server it was made with. It works with that server and newer ones, so put the version of the oldest server your app talks to in place of `VERSION`.

It needs Java 8 or Android 8.0 (API level 26), and Kotlin 2.2.

## Give it a token

Sign in with an OAuth library. It gives you an access token, which lasts 15 minutes, and a refresh token.

**Never run two refreshes at once.** Each refresh replaces the refresh token, and a server that sees an old one signs the app out. This interceptor makes every request wait for the same refresh:

```kotlin
import java.io.IOException
import okhttp3.Interceptor
import okhttp3.Response

class AccessToken(private val refresh: () -> Pair<String, Long>) : Interceptor {
    private var token = ""
    private var expiry = 0L

    @Synchronized
    fun current(): String {
        if (System.currentTimeMillis() > expiry - 60_000) {
            val (fresh, lifetime) = refresh()
            token = fresh
            expiry = System.currentTimeMillis() + lifetime * 1000
        }
        return token
    }

    override fun intercept(chain: Interceptor.Chain): Response {
        // OkHttp gives the caller an IOException. Any other exception here would stop an Android app.
        val token = try { current() } catch (error: Exception) { throw IOException("No access token", error) }
        return chain.proceed(chain.request().newBuilder().header("Authorization", "Bearer $token").build())
    }
}
```

Make one `AccessToken` and one `OkHttpClient` for the whole app:

```kotlin
import fantasma.apis.LeaguesApi
import okhttp3.OkHttpClient

val accessToken = AccessToken {
    // Refresh with your OAuth library here, and return the token and its lifetime in seconds.
    "ACCESS_TOKEN" to 900L
}
val client = OkHttpClient.Builder().addInterceptor(accessToken).build()
val api = LeaguesApi("https://fantasma.example", client)
```

The refresh runs on a thread of OkHttp and must return only when it is done. If your OAuth library has a `suspend` function, call it in `runBlocking`. Do not refresh through this `client`. An Android component with its own `android:process` is another process and does not share the `AccessToken`, so do not refresh there.

## Make a call

```kotlin
val page = api.listLeagues()
for (league in page.leagues) {
    println("${league.name} ${league.role} ${league.createdAt.toLocalDate()}")
}
```

`PublishersApi` and `RegistryApi` have the other calls. You can make a call from any thread, and it stops when its coroutine is cancelled.

OkHttp keeps its threads for a minute after the last call, so a command-line program ends with `exitProcess(0)`.

A newer server can send a role, a change or a competition format that your version does not know. A role is then `UNKNOWN_DEFAULT_OPEN_API`. A change or a format is `Unknown`, with the JSON that the server sent. Ignore it or show something neutral.

```kotlin
import fantasma.models.ChangeView

for (change in api.listLeagueChanges(page.leagues[0].id, after = 0).changes) {
    when (change) {
        is ChangeView.MatchdayscoredWrapper -> println("matchday ${change.value.matchday} is scored")
        is ChangeView.Unknown -> println("something new: ${change.value["type"]}")
        else -> {}
    }
}
```

## Read an error

```kotlin
import fantasma.infrastructure.ClientError
import fantasma.infrastructure.ClientException
import fantasma.infrastructure.Serializer
import fantasma.models.Problem
import java.util.UUID

try {
    api.readLeague(UUID.randomUUID())
} catch (error: ClientException) {
    val body = (error.response as ClientError<*>).body as String
    val problem = runCatching { Serializer.kotlinxSerializationJson.decodeFromString<Problem>(body) }.getOrNull()
    println("${error.statusCode} ${problem?.title} ${problem?.detail}")
}
```

A status of 500 or more is a `ServerException`. When no answer came, the error is an `IOException`.

## Page through a list

Pass the `next` of a page as `after`. The last page has no `next`.

```kotlin
import fantasma.models.LeagueView
import java.util.UUID

val leagues = mutableListOf<LeagueView>()
var after: UUID? = null
do {
    val page = api.listLeagues(after = after)
    leagues += page.leagues
    after = page.next
} while (after != null)
println(leagues.size)
```

In `RegistryApi.listPlayers`, pass the `id` of the last player instead.
