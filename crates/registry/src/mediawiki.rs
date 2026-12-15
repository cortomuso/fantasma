use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::Error;
use crate::http::{Client, Endpoint};

/// A wiki's `api.php`, the API every wiki that runs `MediaWiki` serves.
#[derive(Debug, Clone)]
pub struct MediaWiki {
    client: Client,
}

#[derive(Deserialize)]
#[serde(bound = "P: DeserializeOwned")]
struct Response<P> {
    error: Option<ApiError>,
    query: Option<Query<P>>,
}

#[derive(Deserialize)]
struct ApiError {
    code: String,
    info: String,
}

/// What `action=query` returns, its pages deserialized as `P`.
#[derive(Deserialize)]
#[serde(bound = "P: DeserializeOwned")]
pub(crate) struct Query<P> {
    #[serde(default)]
    normalized: Vec<Renamed>,
    #[serde(default)]
    redirects: Vec<Renamed>,
    #[serde(default = "Vec::new")]
    pub pages: Vec<P>,
}

#[derive(Deserialize)]
struct Renamed {
    from: String,
    to: String,
}

impl<P> Query<P> {
    /// The title of the page `title` names once normalized and redirects are followed.
    pub(crate) fn target<'a>(&'a self, title: &'a str) -> &'a str {
        let renamed = |renames: &'a [Renamed], title: &'a str| {
            renames
                .iter()
                .find(|rename| rename.from == title)
                .map_or(title, |rename| rename.to.as_str())
        };
        renamed(&self.redirects, renamed(&self.normalized, title))
    }
}

impl MediaWiki {
    pub fn new(endpoint: Endpoint) -> Result<Self, Error> {
        Ok(Self {
            client: Client::new(endpoint)?,
        })
    }

    /// `action=query` with `params`, in JSON format version 2.
    pub(crate) async fn query<P: DeserializeOwned>(
        &self,
        params: &[(&str, &str)],
    ) -> Result<Query<P>, Error> {
        let mut url = self.client.url().clone();
        url.query_pairs_mut()
            .extend_pairs([
                ("action", "query"),
                ("format", "json"),
                ("formatversion", "2"),
            ])
            .extend_pairs(params);
        let response: Response<P> = self.client.json(|http| http.get(url.clone())).await?;
        if let Some(error) = response.error {
            return Err(Error::Malformed(format!("{}: {}", error.code, error.info)));
        }
        response
            .query
            .ok_or_else(|| Error::Malformed("a query response without a query".to_owned()))
    }
}
