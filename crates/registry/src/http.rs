use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::RETRY_AFTER;
use serde::de::DeserializeOwned;
use url::Url;

use crate::Error;

/// Wikimedia asks every client for a User-Agent naming it and a way to reach its operators.
const USER_AGENT: &str = concat!(
    "fantasma/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/cortomuso/fantasma)"
);

#[derive(Debug, Clone)]
pub struct Endpoint {
    pub url: Url,
    /// Per request, body included.
    pub timeout: Duration,
    pub attempts: u32,
    /// The wait before the second attempt, doubling after each one; a longer `Retry-After` wins.
    pub backoff: Duration,
    /// The longest wait between attempts, so a server asking for hours cannot stall an import.
    pub max_wait: Duration,
}

impl Endpoint {
    /// The Wikidata Query Service, which stops any query at 60 seconds.
    #[must_use]
    #[expect(
        clippy::missing_panics_doc,
        reason = "the URL is a constant that parses"
    )]
    pub fn wikidata() -> Self {
        Self {
            url: Url::parse("https://query.wikidata.org/sparql").expect("a valid URL"),
            timeout: Duration::from_secs(90),
            attempts: 5,
            backoff: Duration::from_secs(5),
            max_wait: Duration::from_secs(300),
        }
    }

    /// The Italian Wikipedia's `api.php`.
    #[must_use]
    #[expect(
        clippy::missing_panics_doc,
        reason = "the URL is a constant that parses"
    )]
    pub fn itwiki() -> Self {
        Self {
            url: Url::parse("https://it.wikipedia.org/w/api.php").expect("a valid URL"),
            timeout: Duration::from_secs(30),
            attempts: 5,
            backoff: Duration::from_secs(5),
            max_wait: Duration::from_secs(300),
        }
    }
}

/// Sends one request at a time and retries rate limits, server errors and timeouts.
/// Building it needs a process-wide rustls crypto provider, which the binary installs.
#[derive(Debug, Clone)]
pub(crate) struct Client {
    http: reqwest::Client,
    endpoint: Endpoint,
}

enum Failure {
    Transient { error: Error, wait: Duration },
    Permanent(Error),
}

impl Failure {
    fn transport(error: reqwest::Error) -> Self {
        if error.is_timeout() || error.is_connect() || error.is_request() || error.is_body() {
            Self::Transient {
                error: error.into(),
                wait: Duration::ZERO,
            }
        } else {
            Self::Permanent(error.into())
        }
    }
}

impl Client {
    pub(crate) fn new(endpoint: Endpoint) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(endpoint.timeout)
            .build()?;
        Ok(Self { http, endpoint })
    }

    pub(crate) fn url(&self) -> &Url {
        &self.endpoint.url
    }

    /// The JSON body of the response to the request `build` makes.
    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
    ) -> Result<T, Error> {
        let mut backoff = self.endpoint.backoff;
        let mut attempt = 1;
        loop {
            match self.send(build(&self.http)).await {
                Ok(body) => return Ok(body),
                Err(Failure::Transient { error, wait }) if attempt < self.endpoint.attempts => {
                    let wait = wait.max(backoff).min(self.endpoint.max_wait);
                    tracing::warn!(%error, attempt, ?wait, url = %self.endpoint.url, "request failed, retrying");
                    tokio::time::sleep(wait).await;
                    backoff *= 2;
                    attempt += 1;
                }
                Err(Failure::Transient { error, .. } | Failure::Permanent(error)) => {
                    return Err(error);
                }
            }
        }
    }

    async fn send<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, Failure> {
        let response = request.send().await.map_err(Failure::transport)?;
        let status = response.status();
        if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
            let wait = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok()?.parse().ok())
                .map_or(Duration::ZERO, Duration::from_secs);
            return Err(Failure::Transient {
                error: Error::Status(status),
                wait,
            });
        }
        if !status.is_success() {
            return Err(Failure::Permanent(Error::Status(status)));
        }
        let body = response.bytes().await.map_err(Failure::transport)?;
        serde_json::from_slice(&body)
            .map_err(|error| Failure::Permanent(Error::Malformed(error.to_string())))
    }
}
