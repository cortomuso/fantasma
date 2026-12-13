use std::time::Instant;

use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderMap, Method};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::KeyValue;
use opentelemetry::metrics::Histogram;
use opentelemetry::propagation::Extractor;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;

struct Headers<'a>(&'a HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(axum::http::HeaderName::as_str).collect()
    }
}

fn route(request: &Request) -> &str {
    request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str)
}

fn method(method: &Method) -> &'static str {
    match *method {
        Method::GET => "GET",
        Method::HEAD => "HEAD",
        Method::POST => "POST",
        Method::PUT => "PUT",
        Method::DELETE => "DELETE",
        Method::CONNECT => "CONNECT",
        Method::OPTIONS => "OPTIONS",
        Method::TRACE => "TRACE",
        Method::PATCH => "PATCH",
        _ => "_OTHER",
    }
}

pub fn span(request: &Request) -> Span {
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let method = method(request.method());
    let name = if method == "_OTHER" { "HTTP" } else { method };
    let span = tracing::info_span!(
        "request",
        otel.name = format!("{name} {}", route(request)),
        otel.kind = "server",
        http.request.method = method,
        http.route = route(request),
        request_id,
        http.response.status_code = tracing::field::Empty,
    );
    let parent = opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.extract(&Headers(request.headers()))
    });
    let _ = span.set_parent(parent);
    span
}

pub fn duration_histogram() -> Histogram<f64> {
    opentelemetry::global::meter("fantasma")
        .f64_histogram("http.server.request.duration")
        .with_unit("s")
        .with_boundaries(vec![
            0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5,
        ])
        .build()
}

pub async fn record_duration(histogram: Histogram<f64>, request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = method(request.method());
    let route = route(&request).to_owned();
    let response = next.run(request).await;
    let status = response.status().as_u16();
    Span::current().record("http.response.status_code", status);
    histogram.record(
        started.elapsed().as_secs_f64(),
        &[
            KeyValue::new("http.request.method", method),
            KeyValue::new("http.route", route),
            KeyValue::new("http.response.status_code", i64::from(status)),
        ],
    );
    response
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::method;

    #[test]
    fn standard_methods_keep_their_name() {
        for standard in [
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::CONNECT,
            Method::OPTIONS,
            Method::TRACE,
            Method::PATCH,
        ] {
            assert_eq!(method(&standard), standard.as_str());
        }
    }

    #[test]
    fn unknown_methods_fold_into_other() {
        let custom = Method::from_bytes(b"FOO1").expect("method");
        assert_eq!(method(&custom), "_OTHER");
    }
}
