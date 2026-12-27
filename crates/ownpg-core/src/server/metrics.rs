use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry_otlp::{Protocol, WithExportConfig};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::metrics::data::ResourceMetrics;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider, Temporality};
use serde::Serialize;

use crate::audit::{Decision, Sink};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::notices::{METRICS_EXPORT, NoticeBoard};
use crate::secrets::text_without_secrets;

pub const EXPORT_INTERVAL: Duration = Duration::from_secs(30);
pub const EXPORT_TIMEOUT: Duration = Duration::from_secs(10);

pub struct Metrics {
    provider: SdkMeterProvider,
    calls: Counter<u64>,
    refusals: Counter<u64>,
    http_rejections: Counter<u64>,
    duration: Histogram<f64>,
    open_handles: Arc<AtomicU64>,
}

struct NotedExporter {
    exporter: opentelemetry_otlp::MetricExporter,
    notices: Arc<NoticeBoard>,
}

impl PushMetricExporter for NotedExporter {
    async fn export(&self, metrics: &ResourceMetrics) -> OTelSdkResult {
        let sent = self.exporter.export(metrics).await;
        match &sent {
            Ok(()) => self
                .notices
                .recovered(&METRICS_EXPORT, "the metrics reach their collector again"),
            Err(error) => self.notices.failing(
                METRICS_EXPORT
                    .report("the metrics do not reach their collector")
                    .because(&error.to_string()),
            ),
        }
        sent
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.exporter.force_flush()
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }

    fn temporality(&self) -> Temporality {
        self.exporter.temporality()
    }
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics").finish_non_exhaustive()
    }
}

impl Metrics {
    #[must_use]
    pub fn metrics_url(endpoint: &str) -> String {
        let trimmed = endpoint.trim().trim_end_matches('/');
        if trimmed.ends_with("/v1/metrics") {
            trimmed.to_owned()
        } else {
            format!("{trimmed}/v1/metrics")
        }
    }

    pub fn start(
        endpoint: &str,
        audit: Arc<Sink>,
        engine: Arc<Engine>,
        notices: Arc<NoticeBoard>,
    ) -> Result<Self> {
        crate::connect::tls::ensure_tls_provider();
        super::http::announce_proxy("metrics export");
        let exporter = opentelemetry_otlp::MetricExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .with_endpoint(Self::metrics_url(endpoint))
            .with_timeout(EXPORT_TIMEOUT)
            .build()
            .map_err(|error| Error::ConfigInvalid {
                setting: "http.otel_endpoint".to_owned(),
                value: text_without_secrets(endpoint),
                detail: text_without_secrets(&format!(
                    "the metrics exporter could not be built: {error}"
                )),
            })?;
        let reader = PeriodicReader::builder(NotedExporter { exporter, notices })
            .with_interval(EXPORT_INTERVAL)
            .build();
        let resource = opentelemetry_sdk::Resource::builder()
            .with_service_name("ownpg")
            .with_attribute(KeyValue::new("service.version", crate::VERSION))
            .build();
        let provider = SdkMeterProvider::builder()
            .with_reader(reader)
            .with_resource(resource)
            .build();
        let meter = provider.meter("ownpg");
        let calls = meter
            .u64_counter("ownpg.calls")
            .with_description("Tool calls by tool and decision")
            .build();
        let refusals = meter
            .u64_counter("ownpg.refusals")
            .with_description("Refused tool calls by error code")
            .build();
        let http_rejections = meter
            .u64_counter("ownpg.http.rejections")
            .with_description("HTTP requests refused before they reached a tool, by reason")
            .build();
        let duration = meter
            .f64_histogram("ownpg.call.duration")
            .with_description("Tool call duration")
            .with_unit("ms")
            .build();
        let open_handles = Arc::new(AtomicU64::new(0));
        let observed = Arc::clone(&open_handles);
        let _gauge = meter
            .u64_observable_gauge("ownpg.open_handles")
            .with_description("Open cursor and transaction handles")
            .with_callback(move |observer| {
                observer.observe(observed.load(Ordering::Relaxed), &[]);
            })
            .build();
        let dropped_source = Arc::clone(&audit);
        let _dropped = meter
            .u64_observable_counter("ownpg.audit.dropped")
            .with_description("Audit lines that could not be written since the server started")
            .with_callback(move |observer| {
                observer.observe(dropped_source.dropped(), &[]);
            })
            .build();
        let _degraded = meter
            .u64_observable_gauge("ownpg.audit.degraded")
            .with_description("1 while the audit log cannot be written, otherwise 0")
            .with_callback(move |observer| {
                observer.observe(
                    u64::from(audit.is_degraded()),
                    &[KeyValue::new("on_failure", audit.on_failure().as_str())],
                );
            })
            .build();
        Self::observe_pool(&meter, &engine);
        tracing::info!(endpoint = %text_without_secrets(endpoint), "metrics export is on");
        Ok(Self {
            provider,
            calls,
            refusals,
            http_rejections,
            duration,
            open_handles,
        })
    }

    fn observe_pool(meter: &opentelemetry::metrics::Meter, engine: &Arc<Engine>) {
        let pool_name = KeyValue::new(
            "db.client.connection.pool.name",
            engine.settings().database.value.clone(),
        );
        let source = Arc::clone(engine);
        let name = pool_name.clone();
        let _connections = meter
            .i64_observable_up_down_counter("db.client.connection.count")
            .with_description("Pooled database connections by state")
            .with_unit("{connection}")
            .with_callback(move |observer| {
                if let Some(status) = source.pool_status() {
                    for (state, gauge) in [("idle", status.idle), ("used", status.used)] {
                        observer.observe(
                            pool_count(gauge),
                            &[
                                name.clone(),
                                KeyValue::new("db.client.connection.state", state),
                            ],
                        );
                    }
                }
            })
            .build();
        let source = Arc::clone(engine);
        let name = pool_name.clone();
        let _max = meter
            .i64_observable_up_down_counter("db.client.connection.max")
            .with_description("The most pooled database connections allowed")
            .with_unit("{connection}")
            .with_callback(move |observer| {
                if let Some(status) = source.pool_status() {
                    observer.observe(pool_count(status.max), std::slice::from_ref(&name));
                }
            })
            .build();
        let source = Arc::clone(engine);
        let _pending = meter
            .i64_observable_up_down_counter("db.client.connection.pending_requests")
            .with_description("Calls waiting for a pooled database connection")
            .with_unit("{request}")
            .with_callback(move |observer| {
                if let Some(status) = source.pool_status() {
                    observer.observe(pool_count(status.waiting), std::slice::from_ref(&pool_name));
                }
            })
            .build();
    }

    pub fn record_call(
        &self,
        tool: &str,
        decision: Decision,
        error_code: Option<&str>,
        duration: Duration,
    ) {
        let outcome = if error_code.is_some() { "error" } else { "ok" };
        let attributes = [
            KeyValue::new("tool", tool.to_owned()),
            KeyValue::new("decision", decision.as_str()),
            KeyValue::new("outcome", outcome),
        ];
        self.calls.add(1, &attributes);
        self.duration.record(
            duration.as_secs_f64() * 1_000.0,
            &[
                KeyValue::new("tool", tool.to_owned()),
                KeyValue::new("outcome", outcome),
            ],
        );
        if decision == Decision::Refused {
            self.refusals.add(
                1,
                &[
                    KeyValue::new("tool", tool.to_owned()),
                    KeyValue::new("code", error_code.unwrap_or("unknown").to_owned()),
                ],
            );
        }
    }

    pub fn record_http_rejection(&self, reason: &'static str) {
        self.http_rejections
            .add(1, &[KeyValue::new("reason", reason)]);
    }

    #[must_use]
    pub fn open_handles_gauge(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.open_handles)
    }

    pub fn set_open_handles(&self, open_handle_count: u64) {
        self.open_handles
            .store(open_handle_count, Ordering::Relaxed);
    }

    pub async fn shutdown(&self) {
        let provider = self.provider.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            if let Err(error) = provider.force_flush() {
                tracing::debug!(%error, "metrics could not be flushed");
            }
            if let Err(error) = provider.shutdown() {
                tracing::debug!(%error, "the metrics provider did not shut down cleanly");
            }
        })
        .await;
        if let Err(error) = outcome {
            tracing::debug!(%error, "the metrics shutdown task ended abnormally");
        }
    }
}

fn pool_count(in_use: usize) -> i64 {
    i64::try_from(in_use).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_in_the_collector_address_is_never_shown() {
        let shown = text_without_secrets("http://sender:hunter2@collector:4318/v1/metrics");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("collector:4318"), "{shown}");
    }

    #[test]
    fn the_metrics_path_is_appended_once() {
        assert_eq!(
            Metrics::metrics_url("http://collector:4318"),
            "http://collector:4318/v1/metrics"
        );
        assert_eq!(
            Metrics::metrics_url("http://collector:4318/"),
            "http://collector:4318/v1/metrics"
        );
        assert_eq!(
            Metrics::metrics_url("https://otel.example/v1/metrics"),
            "https://otel.example/v1/metrics"
        );
    }
}

const HISTORY_INTERVAL: u64 = 25;
const HISTORY_CAP: usize = 200;

#[derive(Debug, Clone, Serialize)]
pub struct HistorySample {
    pub recorded_at: String,
    pub call_count: u64,
    pub error_count: u64,
    pub refusal_count: u64,
    pub http_rejection_count: u64,
    pub in_flight: u64,
}

#[derive(Debug, Default)]
pub struct Counters {
    calls: AtomicU64,
    errors: AtomicU64,
    refusals: AtomicU64,
    http_rejections: AtomicU64,
    in_flight: AtomicU64,
    history: Mutex<VecDeque<HistorySample>>,
}

#[derive(Debug)]
pub struct InFlight<'a>(&'a AtomicU64);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Counters {
    pub fn record_call(&self, was_refused: bool, did_fail: bool) {
        let calls = self.calls.fetch_add(1, Ordering::Relaxed) + 1;
        if was_refused {
            self.refusals.fetch_add(1, Ordering::Relaxed);
        }
        if did_fail {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        if calls == 1 || calls.is_multiple_of(HISTORY_INTERVAL) {
            self.record_history();
        }
    }

    fn record_history(&self) {
        let sample = HistorySample {
            recorded_at: crate::audit::now_rfc3339(),
            call_count: self.calls.load(Ordering::Relaxed),
            error_count: self.errors.load(Ordering::Relaxed),
            refusal_count: self.refusals.load(Ordering::Relaxed),
            http_rejection_count: self.http_rejections.load(Ordering::Relaxed),
            in_flight: self.in_flight.load(Ordering::Relaxed),
        };
        let Ok(mut history) = self.history.lock() else {
            return;
        };
        if history.len() >= HISTORY_CAP {
            history.pop_front();
        }
        history.push_back(sample);
    }

    pub fn record_http_rejection(&self) {
        self.http_rejections.fetch_add(1, Ordering::Relaxed);
    }

    pub fn begin(&self) -> InFlight<'_> {
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        InFlight(&self.in_flight)
    }

    #[must_use]
    pub fn in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn snapshot(&self) -> serde_json::Value {
        serde_json::json!({
            "calls": self.calls.load(Ordering::Relaxed),
            "errors": self.errors.load(Ordering::Relaxed),
            "refusals": self.refusals.load(Ordering::Relaxed),
            "httpRejections": self.http_rejections.load(Ordering::Relaxed),
            "inFlight": self.in_flight.load(Ordering::Relaxed),
        })
    }

    #[must_use]
    pub fn history(&self) -> serde_json::Value {
        let samples: Vec<HistorySample> = self
            .history
            .lock()
            .map(|history| history.iter().cloned().collect())
            .unwrap_or_default();
        serde_json::json!({"samples": samples})
    }

    #[must_use]
    pub fn prometheus(&self) -> String {
        let mut text = String::new();
        for (name, kind, help, counter_value) in [
            (
                "ownpg_calls_total",
                "counter",
                "Tool calls since the server started.",
                self.calls.load(Ordering::Relaxed),
            ),
            (
                "ownpg_errors_total",
                "counter",
                "Tool calls that returned an error since the server started.",
                self.errors.load(Ordering::Relaxed),
            ),
            (
                "ownpg_refusals_total",
                "counter",
                "Tool calls refused since the server started.",
                self.refusals.load(Ordering::Relaxed),
            ),
            (
                "ownpg_http_rejections_total",
                "counter",
                "HTTP requests refused before they reached a tool since the server started.",
                self.http_rejections.load(Ordering::Relaxed),
            ),
            (
                "ownpg_in_flight",
                "gauge",
                "Tool calls running right now.",
                self.in_flight.load(Ordering::Relaxed),
            ),
        ] {
            text.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} {kind}\n{name} {counter_value}\n"
            ));
        }
        text
    }
}

#[cfg(test)]
mod counter_tests {
    use super::*;

    #[test]
    fn counters_track_calls_errors_refusals_and_in_flight() {
        let counters = Counters::default();
        let in_flight = counters.begin();
        counters.record_call(false, false);
        counters.record_call(true, true);
        counters.record_http_rejection();
        assert_eq!(counters.in_flight(), 1);
        drop(in_flight);
        let snapshot = counters.snapshot();
        assert_eq!(snapshot["calls"], 2);
        assert_eq!(snapshot["errors"], 1);
        assert_eq!(snapshot["refusals"], 1);
        assert_eq!(snapshot["httpRejections"], 1);
        assert_eq!(snapshot["inFlight"], 0);
    }

    #[test]
    fn a_sample_records_the_counters_and_the_history_is_capped() {
        let counters = Counters::default();
        counters.record_call(true, true);
        let first = counters.history();
        let samples = first["samples"].as_array().expect("samples is an array");
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0]["call_count"], 1);
        assert_eq!(samples[0]["error_count"], 1);
        assert_eq!(samples[0]["refusal_count"], 1);
        assert_eq!(samples[0]["http_rejection_count"], 0);
        assert_eq!(samples[0]["in_flight"], 0);
        assert!(
            samples[0]["recorded_at"]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{first}"
        );
        let history_seconds = HISTORY_CAP as u64 * HISTORY_INTERVAL;
        for _ in 0..history_seconds {
            counters.record_call(false, false);
        }
        let history = counters.history();
        let samples = history["samples"].as_array().expect("samples is an array");
        assert_eq!(samples.len(), HISTORY_CAP);
        assert_eq!(
            samples.last().expect("the newest sample")["call_count"],
            HISTORY_CAP as u64 * HISTORY_INTERVAL
        );
    }

    #[test]
    fn the_prometheus_rendering_carries_a_type_line_and_the_value_for_every_counter() {
        let counters = Counters::default();
        counters.record_call(true, true);
        let _in_flight = counters.begin();
        let text = counters.prometheus();
        assert!(text.contains("# TYPE ownpg_calls_total counter"));
        assert!(text.contains("ownpg_calls_total 1\n"));
        assert!(text.contains("# TYPE ownpg_errors_total counter"));
        assert!(text.contains("ownpg_errors_total 1\n"));
        assert!(text.contains("ownpg_refusals_total 1\n"));
        assert!(text.contains("ownpg_http_rejections_total 0\n"));
        assert!(text.contains("# TYPE ownpg_in_flight gauge"));
        assert!(text.contains("ownpg_in_flight 1\n"));
    }
}
