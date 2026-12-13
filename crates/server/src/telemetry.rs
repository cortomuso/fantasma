use anyhow::bail;
use clap::ValueEnum;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Default)]
pub struct Guard {
    tracer: Option<SdkTracerProvider>,
    meter: Option<SdkMeterProvider>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(tracer) = self.tracer.take() {
            let _ = tracer.shutdown();
        }
        if let Some(meter) = self.meter.take() {
            let _ = meter.shutdown();
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Export {
    traces: bool,
    metrics: bool,
    service_name: Option<&'static str>,
}

fn export(env: impl Fn(&str) -> Option<String>) -> anyhow::Result<Export> {
    for key in [
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
        "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
    ] {
        if let Some(protocol) = env(key)
            && protocol != "http/protobuf"
        {
            bail!("{key}={protocol} is not supported, use http/protobuf");
        }
    }
    let disabled = env("OTEL_SDK_DISABLED").is_some_and(|value| value.eq_ignore_ascii_case("true"));
    let endpoint = env("OTEL_EXPORTER_OTLP_ENDPOINT").is_some();
    let signal = |exporter: &str, signal_endpoint: &str| -> anyhow::Result<bool> {
        match env(exporter).as_deref() {
            Some("none") => Ok(false),
            Some("otlp") => Ok(!disabled),
            None => Ok(!disabled && (endpoint || env(signal_endpoint).is_some())),
            Some(other) => bail!("{exporter}={other} is not supported, use otlp or none"),
        }
    };
    let traces = signal("OTEL_TRACES_EXPORTER", "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")?;
    let metrics = signal(
        "OTEL_METRICS_EXPORTER",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    )?;
    for (enabled, signal_endpoint) in [
        (traces, "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"),
        (metrics, "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT"),
    ] {
        let key = if env(signal_endpoint).is_some() {
            signal_endpoint
        } else {
            "OTEL_EXPORTER_OTLP_ENDPOINT"
        };
        if enabled && env(key).is_some_and(|endpoint| is_https(&endpoint)) {
            bail!("{key} uses https, but OTLP export is plain HTTP only: use a local collector");
        }
    }
    Ok(Export {
        traces,
        metrics,
        service_name: env("OTEL_SERVICE_NAME").is_none().then_some("fantasma"),
    })
}

fn is_https(endpoint: &str) -> bool {
    endpoint
        .trim_start()
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

pub fn init(format: LogFormat) -> anyhow::Result<Guard> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let logs = match format {
        LogFormat::Text => tracing_subscriber::fmt::layer().boxed(),
        LogFormat::Json => tracing_subscriber::fmt::layer().json().boxed(),
    };
    let export = export(|key| std::env::var(key).ok())?;
    let mut resource = Resource::builder().with_attribute(opentelemetry::KeyValue::new(
        "service.version",
        env!("CARGO_PKG_VERSION"),
    ));
    if let Some(name) = export.service_name {
        resource = resource.with_service_name(name);
    }
    let resource = resource.build();

    let mut guard = Guard::default();
    if export.traces {
        let tracer = SdkTracerProvider::builder()
            .with_resource(resource.clone())
            .with_batch_exporter(
                opentelemetry_otlp::SpanExporter::builder()
                    .with_http()
                    .build()?,
            )
            .build();
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
        opentelemetry::global::set_tracer_provider(tracer.clone());
        guard.tracer = Some(tracer);
    }
    if export.metrics {
        let meter = SdkMeterProvider::builder()
            .with_resource(resource)
            .with_periodic_exporter(
                opentelemetry_otlp::MetricExporter::builder()
                    .with_http()
                    .build()?,
            )
            .build();
        opentelemetry::global::set_meter_provider(meter.clone());
        guard.meter = Some(meter);
    }

    let otel = guard
        .tracer
        .as_ref()
        .map(|tracer| tracing_opentelemetry::layer().with_tracer(tracer.tracer("fantasma")));
    tracing_subscriber::registry()
        .with(filter)
        .with(logs)
        .with(otel)
        .try_init()?;
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::{Export, export};

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| vars.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn exports_nothing_without_an_endpoint() {
        assert_eq!(
            export(env(&[])).expect("export"),
            Export {
                traces: false,
                metrics: false,
                service_name: Some("fantasma"),
            }
        );
    }

    #[test]
    fn the_shared_endpoint_enables_both_signals() {
        let export = export(env(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://collector:4318",
        )]))
        .expect("export");
        assert!(export.traces && export.metrics);
    }

    #[test]
    fn signal_endpoints_enable_one_signal_each() {
        let traces = export(env(&[(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://c/v1/traces",
        )]))
        .expect("export");
        assert!(traces.traces && !traces.metrics);
        let metrics = export(env(&[(
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
            "http://c/v1/metrics",
        )]))
        .expect("export");
        assert!(!metrics.traces && metrics.metrics);
    }

    #[test]
    fn otel_service_name_wins_over_the_default() {
        let export = export(env(&[("OTEL_SERVICE_NAME", "fantasma-eu")])).expect("export");
        assert_eq!(export.service_name, None);
    }

    #[test]
    fn rejects_unsupported_protocols() {
        for key in [
            "OTEL_EXPORTER_OTLP_PROTOCOL",
            "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
            "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
        ] {
            assert!(export(env(&[(key, "grpc")])).is_err(), "{key}");
            assert!(export(env(&[(key, "http/protobuf")])).is_ok(), "{key}");
        }
    }

    const ENDPOINT: (&str, &str) = ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318");

    #[test]
    fn the_sdk_can_be_disabled() {
        let export = export(env(&[ENDPOINT, ("OTEL_SDK_DISABLED", "TRUE")])).expect("export");
        assert!(!export.traces && !export.metrics);
    }

    #[test]
    fn a_none_exporter_turns_its_signal_off() {
        let traces_off =
            export(env(&[ENDPOINT, ("OTEL_TRACES_EXPORTER", "none")])).expect("export");
        assert!(!traces_off.traces && traces_off.metrics);
        let metrics_off =
            export(env(&[ENDPOINT, ("OTEL_METRICS_EXPORTER", "none")])).expect("export");
        assert!(metrics_off.traces && !metrics_off.metrics);
    }

    #[test]
    fn an_otlp_exporter_turns_its_signal_on_with_the_default_endpoint() {
        let export = export(env(&[("OTEL_METRICS_EXPORTER", "otlp")])).expect("export");
        assert!(!export.traces && export.metrics);
    }

    #[test]
    fn rejects_https_endpoints() {
        for key in [
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        ] {
            assert!(
                export(env(&[(key, "https://collector.example")])).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn rejects_https_in_any_case_and_with_leading_whitespace() {
        for endpoint in ["HTTPS://collector.example", " https://collector.example"] {
            assert!(
                export(env(&[("OTEL_EXPORTER_OTLP_ENDPOINT", endpoint)])).is_err(),
                "{endpoint:?}"
            );
        }
    }

    #[test]
    fn ignores_https_endpoints_of_signals_that_are_off() {
        let https = ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector.example");
        assert!(export(env(&[https, ("OTEL_SDK_DISABLED", "true")])).is_ok());
        assert!(
            export(env(&[
                https,
                ("OTEL_TRACES_EXPORTER", "none"),
                ("OTEL_METRICS_EXPORTER", "none"),
            ]))
            .is_ok()
        );
        assert!(
            export(env(&[
                (
                    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                    "https://collector.example/v1/traces"
                ),
                ("OTEL_TRACES_EXPORTER", "none"),
            ]))
            .is_ok()
        );
    }

    #[test]
    fn signal_endpoints_override_an_https_shared_endpoint() {
        let shared = ("OTEL_EXPORTER_OTLP_ENDPOINT", "https://collector.example");
        let traces = (
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://localhost:4318/v1/traces",
        );
        let metrics = (
            "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
            "http://localhost:4318/v1/metrics",
        );
        assert!(export(env(&[shared, traces, metrics])).is_ok());
        assert!(export(env(&[shared, traces])).is_err());
    }

    #[test]
    fn rejects_unsupported_exporters() {
        assert!(export(env(&[("OTEL_TRACES_EXPORTER", "zipkin")])).is_err());
        assert!(export(env(&[("OTEL_METRICS_EXPORTER", "prometheus")])).is_err());
    }
}
