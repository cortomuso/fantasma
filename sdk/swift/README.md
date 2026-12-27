# Fantasma for Swift

The league API of a Fantasma server, in Swift 6 with `async` calls and no dependencies. The files in `Fantasma/` are generated. The API of a server is at its `/openapi.json`.

The code in `sdk/` is under the [MIT licence](../LICENSE), so an app that uses it keeps its own licence. The server is under the AGPL-3.0.

## Add the package

In Xcode, choose **File > Add Package Dependencies** and enter `https://github.com/cortomuso/fantasma`. In a `Package.swift`, add the package and its product:

```
.package(url: "https://github.com/cortomuso/fantasma", exact: "0.1.1")
```

```
.product(name: "Fantasma", package: "fantasma")
```

The SDK has the version of the server it was made with. It works with that server and newer ones, so take the version of the oldest server your app talks to.

## Give it a token

Sign in with the OAuth library of your platform. It gives you an access token, which lasts 15 minutes, and a refresh token.

**Never run two refreshes at once.** Each refresh replaces the refresh token, and a server that sees an old one signs the app out. This actor makes every request wait for the same refresh:

```swift
import Fantasma
import Foundation

actor AccessToken: OpenAPIInterceptor {
    private let refresh: @Sendable () async throws -> (token: String, lifetime: TimeInterval)
    private var token = ""
    private var expiry = Date.distantPast
    private var running: Task<String, any Error>?

    init(refresh: @escaping @Sendable () async throws -> (token: String, lifetime: TimeInterval)) {
        self.refresh = refresh
    }

    func current() async throws -> String {
        if let running { return try await running.value }
        if expiry.timeIntervalSinceNow > 60 { return token }
        let task = Task {
            defer { running = nil }
            let fresh = try await refresh()
            token = fresh.token
            expiry = Date(timeIntervalSinceNow: fresh.lifetime)
            return token
        }
        running = task
        return try await task.value
    }

    nonisolated func intercept<T>(
        urlRequest: URLRequest, urlSession: URLSessionProtocol, requestBuilder: RequestBuilder<T>,
        completion: @escaping @Sendable (Result<URLRequest, any Error>) -> Void
    ) {
        Task {
            do {
                var request = urlRequest
                request.setValue("Bearer \(try await current())", forHTTPHeaderField: "Authorization")
                completion(.success(request))
            } catch {
                completion(.failure(error))
            }
        }
    }

    nonisolated func retry<T>(
        urlRequest: URLRequest, urlSession: URLSessionProtocol, requestBuilder: RequestBuilder<T>,
        data: Data?, response: URLResponse?, error: any Error,
        completion: @escaping @Sendable (OpenAPIInterceptorRetry) -> Void
    ) {
        completion(.dontRetry)
    }
}
```

Make one `AccessToken` for the whole app and give it the refresh call of your OAuth library. An app extension is another process, so do not refresh there. On Linux, also import `FoundationNetworking`.

```swift
let accessToken = AccessToken {
    // Refresh with your OAuth library here.
    (token: "ACCESS_TOKEN", lifetime: 900)
}
let api = FantasmaAPIConfiguration(basePath: "https://fantasma.example", interceptor: accessToken)
```

## Make a call

```swift
let page = try await LeaguesAPI.listLeagues(apiConfiguration: api)
for league in page.leagues {
    print(league.name, league.role)
}
```

A newer server can send a role, a change or a competition format that your version does not know. You then get the case `unknownDefaultOpenApi`. Ignore it or show something neutral.

## Read an error

```swift
do {
    _ = try await LeaguesAPI.readLeague(leagueId: UUID(), apiConfiguration: api)
} catch ErrorResponse.error(let status, let body, _, let cause) {
    if let body, let problem = try? JSONDecoder().decode(Problem.self, from: body) {
        print(status, problem.title, problem.detail ?? "")
    } else {
        print("No answer from the API:", cause)
    }
}
```

## Page through a list

Pass the `next` of a page as `after`. The last page has no `next`.

```swift
var leagues: [LeagueView] = []
var after: UUID?
repeat {
    let page = try await LeaguesAPI.listLeagues(after: after, apiConfiguration: api)
    leagues += page.leagues
    after = page.next
} while after != nil
print(leagues.count)
```

In `RegistryAPI.listPlayers`, pass the `id` of the last player instead.
