use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use fantasma_api::{Config, Keys, Limits, router};
use fantasma_auth::Unconfigured;
use fantasma_store::Db;
use opentelemetry::trace::TraceId;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::metrics::data::{
    AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use tracing_subscriber::layer::SubscriberExt;
use url::Url;

fn config(request_timeout: Duration) -> Config {
    Config {
        request_timeout,
        public_url: Url::parse("http://localhost:8080").expect("url"),
    }
}

fn app(db: Db, config: &Config) -> Router {
    router(
        db,
        Arc::new(Unconfigured),
        Keys::default(),
        Limits::default(),
        config,
    )
}

struct Telemetry {
    spans: InMemorySpanExporter,
    tracer: SdkTracerProvider,
    metrics: InMemoryMetricExporter,
    meter: SdkMeterProvider,
    _subscriber: tracing::subscriber::DefaultGuard,
}

impl Telemetry {
    fn install() -> Self {
        let spans = InMemorySpanExporter::default();
        let tracer = SdkTracerProvider::builder()
            .with_simple_exporter(spans.clone())
            .build();
        let metrics = InMemoryMetricExporter::default();
        let meter = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metrics.clone()).build())
            .build();
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        opentelemetry::global::set_meter_provider(meter.clone());
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(tracer.tracer("test")));
        Self {
            spans,
            tracer,
            metrics,
            meter,
            _subscriber: tracing::subscriber::set_default(subscriber),
        }
    }

    fn span(&self, name: &str) -> SpanData {
        self.tracer.force_flush().expect("flush spans");
        self.spans
            .get_finished_spans()
            .expect("spans")
            .into_iter()
            .find(|span| span.name == name)
            .expect("request span")
    }

    /// Attributes of the single `http.server.request.duration` data point.
    fn duration_attributes(&self) -> Vec<String> {
        self.meter.force_flush().expect("flush metrics");
        let exported = self.metrics.get_finished_metrics().expect("metrics");
        let histogram = exported
            .iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(ScopeMetrics::metrics)
            .find(|metric| metric.name() == "http.server.request.duration")
            .expect("duration metric");
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = histogram.data() else {
            panic!("duration is not an f64 histogram");
        };
        let point = histogram.data_points().next().expect("data point");
        assert_eq!(point.count(), 1);
        point
            .attributes()
            .map(|kv| format!("{}={}", kv.key, kv.value))
            .collect()
    }
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn continues_the_callers_trace_and_records_request_duration(pool: PgPool) {
    let telemetry = Telemetry::install();

    let response = app(Db::from_pool(pool), &config(Duration::from_secs(5)))
        .oneshot(
            Request::get("/healthz")
                .header(
                    "traceparent",
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                )
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    drop(response);

    assert_eq!(
        telemetry.span("GET /healthz").span_context.trace_id(),
        TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").expect("trace id")
    );
    let attributes = telemetry.duration_attributes();
    assert!(attributes.contains(&"http.route=/healthz".to_owned()));
    assert!(attributes.contains(&"http.response.status_code=204".to_owned()));
}

#[tokio::test]
async fn records_requests_that_time_out() {
    let telemetry = Telemetry::install();
    // Accepts connections but never answers the Postgres handshake.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = silent.local_addr().expect("address");
    let pool = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(30))
        .connect_lazy(&format!("postgres://nobody@{address}/nothing"))
        .expect("lazy pool");
    let config = config(Duration::from_millis(50));

    let response = app(Db::from_pool(pool), &config)
        .oneshot(
            Request::get("/readyz")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("response");
    drop(response);

    let span = telemetry.span("GET /readyz");
    assert!(
        span.attributes
            .iter()
            .any(|kv| kv.key.as_str() == "http.response.status_code" && kv.value.as_str() == "408"),
        "span status: {:?}",
        span.attributes
    );
    let attributes = telemetry.duration_attributes();
    assert!(attributes.contains(&"http.route=/readyz".to_owned()));
    assert!(attributes.contains(&"http.response.status_code=408".to_owned()));
}

#[sqlx::test(migrator = "fantasma_store::MIGRATOR")]
async fn unknown_methods_share_one_metric_series(pool: PgPool) {
    let metrics = InMemoryMetricExporter::default();
    let meter = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(metrics.clone()).build())
        .build();
    opentelemetry::global::set_meter_provider(meter.clone());
    let app = app(Db::from_pool(pool), &config(Duration::from_secs(5)));
    for name in ["FOO1", "FOO2"] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(name)
                    .uri("/healthz")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        drop(response);
    }
    meter.force_flush().expect("flush metrics");

    let exported = metrics.get_finished_metrics().expect("metrics");
    let histogram = exported
        .iter()
        .flat_map(ResourceMetrics::scope_metrics)
        .flat_map(ScopeMetrics::metrics)
        .find(|metric| metric.name() == "http.server.request.duration")
        .expect("duration metric");
    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = histogram.data() else {
        panic!("duration is not an f64 histogram");
    };
    let points: Vec<_> = histogram.data_points().collect();
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].count(), 2);
    assert!(
        points[0]
            .attributes()
            .any(|kv| kv.key.as_str() == "http.request.method" && kv.value.as_str() == "_OTHER")
    );
}
