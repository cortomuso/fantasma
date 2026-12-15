use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::Error;
use crate::http::{Client, Endpoint};

/// A SPARQL endpoint.
#[derive(Debug, Clone)]
pub struct Sparql {
    client: Client,
}

#[derive(Deserialize)]
#[serde(bound = "T: DeserializeOwned")]
struct Results<T> {
    results: Bindings<T>,
}

#[derive(Deserialize)]
#[serde(bound = "T: DeserializeOwned")]
struct Bindings<T> {
    bindings: Vec<T>,
}

impl Sparql {
    pub fn new(endpoint: Endpoint) -> Result<Self, Error> {
        Ok(Self {
            client: Client::new(endpoint)?,
        })
    }

    /// The query's result rows, each deserialized from its variable bindings.
    pub(crate) async fn select<T: DeserializeOwned>(&self, query: &str) -> Result<Vec<T>, Error> {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("query", query)
            .finish();
        let results: Results<T> = self
            .client
            .json(|http| {
                http.post(self.client.url().clone())
                    .header(ACCEPT, "application/sparql-results+json")
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(form.clone())
            })
            .await?;
        Ok(results.results.bindings)
    }
}
