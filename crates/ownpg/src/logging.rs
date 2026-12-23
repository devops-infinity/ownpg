use std::io;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SpanData, SpanExporter};
use ownpg_core::config::AppPaths;
use ownpg_core::notices::{LOG_FILE, TRACE_EXPORT, failing_outside, recovered_outside};
use ownpg_core::{Error, Result};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer};

use crate::cli::{GlobalArgs, LogFormatOption};

#[derive(Debug)]
pub(crate) struct LogGuard {
    _worker: Option<tracing_appender::non_blocking::WorkerGuard>,
    _tracer: Option<opentelemetry_sdk::trace::SdkTracerProvider>,
}

pub(crate) fn log_filter(global: &GlobalArgs, rust_log: Option<&str>) -> EnvFilter {
    let base = match (global.quiet, global.verbose) {
        (true, _) => "error",
        (false, 0) => "warn,ownpg=info,ownpg_core=info,rmcp=warn",
        (false, 1) => "info,ownpg=debug,ownpg_core=debug",
        (false, _) => "trace",
    };
    let mut env_filter = rust_log.map_or_else(
        || EnvFilter::new(base),
        |filter_text| EnvFilter::builder().parse_lossy(filter_text),
    );
    let names_protocol_target =
        rust_log.is_some_and(|filter_text| filter_text.contains(PROTOCOL_TARGET));
    if !global.quiet
        && !names_protocol_target
        && (global.verbose > 0 || rust_log.is_some())
        && let Ok(parsed) = PROTOCOL_PAYLOAD_CAP.parse()
    {
        env_filter = env_filter.add_directive(parsed);
    }
    if global.quiet {
        for directive in ["ownpg=error", "ownpg_core=error"] {
            if let Ok(parsed) = directive.parse() {
                env_filter = env_filter.add_directive(parsed);
            }
        }
    } else if global.verbose > 0 && rust_log.is_some() {
        let level = if global.verbose == 1 {
            "debug"
        } else {
            "trace"
        };
        for target in ["ownpg", "ownpg_core"] {
            if let Ok(parsed) = format!("{target}={level}").parse() {
                env_filter = env_filter.add_directive(parsed);
            }
        }
    }
    env_filter
}

#[derive(Default)]
struct EscapedFields(tracing_subscriber::fmt::format::DefaultFields);

impl<'writer> tracing_subscriber::fmt::FormatFields<'writer> for EscapedFields {
    fn format_fields<R: tracing_subscriber::field::RecordFields>(
        &self,
        mut writer: tracing_subscriber::fmt::format::Writer<'writer>,
        fields: R,
    ) -> std::fmt::Result {
        let mut buffer = String::new();
        self.0.format_fields(
            tracing_subscriber::fmt::format::Writer::new(&mut buffer),
            fields,
        )?;
        std::fmt::Write::write_str(&mut writer, &escape_controls(&buffer))
    }
}

struct PersonLines;

impl<S, N> tracing_subscriber::fmt::FormatEvent<S, N> for PersonLines
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
    N: for<'writer> tracing_subscriber::fmt::FormatFields<'writer> + 'static,
{
    fn format_event(
        &self,
        context: &tracing_subscriber::fmt::FmtContext<'_, S, N>,
        mut writer: tracing_subscriber::fmt::format::Writer<'_>,
        event: &tracing::Event<'_>,
    ) -> std::fmt::Result {
        match *event.metadata().level() {
            tracing::Level::ERROR => writer.write_str("error: ")?,
            tracing::Level::WARN => writer.write_str("warning: ")?,
            _ => {}
        }
        context
            .field_format()
            .format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push(character),
            character if character.is_control() => {
                out.push_str(&format!("\\u{{{:04x}}}", u32::from(character)))
            }
            character => out.push(character),
        }
    }
    out
}

struct NotedLogFile<W> {
    appender: W,
    has_failed: bool,
}

impl<W> NotedLogFile<W> {
    fn follow<T>(&mut self, written: io::Result<T>) -> io::Result<T> {
        match &written {
            Ok(_) if self.has_failed => {
                self.has_failed = false;
                recovered_outside(&LOG_FILE, "the log file is written again");
            }
            Err(error) if !self.has_failed => {
                self.has_failed = true;
                failing_outside(
                    LOG_FILE
                        .report("the log file cannot be written")
                        .because(&error.to_string()),
                );
            }
            _ => {}
        }
        written
    }
}

impl<W: io::Write> io::Write for NotedLogFile<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.appender.write(bytes);
        self.follow(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        let flushed = self.appender.flush();
        self.follow(flushed)
    }
}

#[derive(Debug)]
struct NotedSpanExporter {
    exporter: opentelemetry_otlp::SpanExporter,
}

impl SpanExporter for NotedSpanExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let sent = self.exporter.export(batch).await;
        match &sent {
            Ok(()) => recovered_outside(&TRACE_EXPORT, "the traces reach their collector again"),
            Err(error) => failing_outside(
                TRACE_EXPORT
                    .report("the traces do not reach their collector")
                    .because(&error.to_string()),
            ),
        }
        sent
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.exporter.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.exporter.force_flush()
    }

    fn set_resource(&mut self, resource: &opentelemetry_sdk::Resource) {
        self.exporter.set_resource(resource);
    }
}

fn open_log_file(
    target: &Path,
) -> Result<(tracing_appender::rolling::RollingFileAppender, PathBuf)> {
    let directory = target.parent().unwrap_or(Path::new("."));
    let unwritable = |source: io::Error| Error::OutputUnwritable {
        target: directory.display().to_string(),
        source,
    };
    let (prefix, suffix) = rolled_file_name(target);
    ownpg_core::config::profile::create_private_directory(directory).map_err(unwritable)?;
    let builder = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .max_log_files(MAX_LOG_FILES)
        .filename_prefix(prefix);
    let builder = match suffix {
        Some(suffix) => builder.filename_suffix(suffix),
        None => builder,
    };
    let appender = builder
        .build(directory)
        .map_err(|error| unwritable(io::Error::other(error.to_string())))?;
    Ok((appender, directory.to_path_buf()))
}

pub(crate) fn init(
    global: &GlobalArgs,
    paths: &AppPaths,
    is_human_output: bool,
    trace_endpoint: Option<&str>,
) -> Result<LogGuard> {
    let rust_log = std::env::var("RUST_LOG").ok();
    let env_filter = log_filter(global, rust_log.as_deref());
    let stderr_layer = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .with_target(false)
        .with_writer(io::stderr);
    let is_plain = is_human_output && global.verbose == 0 && !global.quiet;
    let stderr_layer = match (global.log_format, is_plain) {
        (LogFormatOption::Text, true) => stderr_layer
            .fmt_fields(EscapedFields::default())
            .event_format(PersonLines)
            .boxed(),
        (LogFormatOption::Text, false) => stderr_layer.fmt_fields(EscapedFields::default()).boxed(),
        (LogFormatOption::Json, _) => stderr_layer.json().flatten_event(true).boxed(),
    };
    let opened = match &global.log_file {
        Some(path) => match open_log_file(&resolve_log_path(path, paths)) {
            Ok(opened) => Some(opened),
            Err(error) if is_human_output => return Err(error),
            Err(error) => {
                failing_outside(
                    LOG_FILE
                        .report(&format!("the log file cannot be opened: {error}"))
                        .because(&ownpg_core::error::cause_chain(&error).join(": ")),
                );
                None
            }
        },
        None => None,
    };
    let (file_layer, worker) = match opened {
        Some((appender, directory)) => {
            let (writer, guard) = tracing_appender::non_blocking(NotedLogFile {
                appender,
                has_failed: false,
            });
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(writer);
            let layer = match global.log_format {
                LogFormatOption::Text => layer.fmt_fields(EscapedFields::default()).boxed(),
                LogFormatOption::Json => layer.json().flatten_event(true).boxed(),
            };
            (Some((layer, directory)), Some(guard))
        }
        None => (None, None),
    };
    let (file_layer, shared_directory) = match file_layer {
        Some((layer, directory)) => (
            Some(layer),
            readable_by_others(&directory).then_some(directory),
        ),
        None => (None, None),
    };
    let (otel_layer, tracer) = match trace_endpoint {
        Some(endpoint) => {
            ownpg_core::connect::tls::ensure_tls_provider();
            match opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_endpoint(trace_url(endpoint))
                .build()
            {
                Ok(exporter) => {
                    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
                        .with_batch_exporter(NotedSpanExporter { exporter })
                        .build();
                    let layer =
                        tracing_opentelemetry::layer().with_tracer(provider.tracer("ownpg"));
                    (Some(layer), Some(provider))
                }
                Err(error) => {
                    failing_outside(
                        TRACE_EXPORT
                            .report("the traces are off, because their exporter could not be built")
                            .because(&error.to_string()),
                    );
                    if is_human_output {
                        let _ = writeln!(
                            io::stderr(),
                            "ownpg: the trace exporter could not be built: {error}"
                        );
                    }
                    (None, None)
                }
            }
        }
        None => (None, None),
    };
    tracing_subscriber::registry()
        .with(env_filter)
        .with(stderr_layer)
        .with(file_layer)
        .with(otel_layer)
        .try_init()
        .map_err(|error| Error::ProtocolFailed {
            detail: format!("the log subscriber could not start: {error}"),
        })?;
    if let Some(directory) = shared_directory {
        tracing::warn!(
            directory = %directory.display(),
            "the log directory is readable by other users, and log files created there inherit that access"
        );
    }
    Ok(LogGuard {
        _worker: worker,
        _tracer: tracer,
    })
}

#[must_use]
pub(crate) fn trace_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

const MAX_LOG_FILES: usize = 8;
const PROTOCOL_TARGET: &str = "rmcp";
const PROTOCOL_PAYLOAD_CAP: &str = "rmcp=info";

fn rolled_file_name(target: &Path) -> (String, Option<String>) {
    let stem = target
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty());
    let extension = target
        .extension()
        .map(|extension| extension.to_string_lossy().into_owned())
        .filter(|extension| !extension.is_empty());
    match (stem, extension) {
        (Some(stem), Some(extension)) => (stem, Some(extension)),
        (Some(stem), None) => (stem, None),
        (None, _) => ("ownpg".to_owned(), Some("log".to_owned())),
    }
}

#[cfg(unix)]
fn readable_by_others(directory: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(directory).is_ok_and(|metadata| metadata.permissions().mode() & 0o077 != 0)
}

#[cfg(not(unix))]
fn readable_by_others(_directory: &Path) -> bool {
    false
}

pub(crate) fn resolve_log_path(path: &Path, paths: &AppPaths) -> std::path::PathBuf {
    if path.components().count() > 1 || path.is_absolute() {
        path.to_path_buf()
    } else {
        paths.log_dir.join(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_line_break_in_a_logged_value_cannot_start_a_fake_log_line() {
        assert_eq!(escape_controls("a\nb\rc\td\u{1b}"), "a\\nb\\rc\td\\u{001b}");
        let captured = Captured::default();
        let writer = captured.clone();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .fmt_fields(EscapedFields::default())
            .with_writer(move || writer.clone());
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                detail = %"one\n2026-09-24T00:00:00Z  INFO forged",
                "a message\nwith a break"
            );
        });
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("one\\n2026-09-24"), "{text}");
    }

    #[test]
    fn a_command_for_a_person_logs_the_level_as_a_word_and_no_time() {
        let captured = Captured::default();
        let writer = captured.clone();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .fmt_fields(EscapedFields::default())
            .event_format(PersonLines)
            .with_writer(move || writer.clone());
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(code = "x.y", "a setting is ignored");
            tracing::info!("plain words");
        });
        let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            text,
            "warning: a setting is ignored code=\"x.y\"\nplain words\n"
        );
    }

    fn global(verbose: u8, quiet: bool) -> GlobalArgs {
        GlobalArgs {
            verbose,
            quiet,
            ..GlobalArgs::default()
        }
    }

    #[test]
    fn verbosity_and_rust_log_compose() {
        let default = log_filter(&global(0, false), None).to_string();
        for directive in ["warn", "ownpg=info", "ownpg_core=info", "rmcp=warn"] {
            assert!(default.contains(directive), "{default}");
        }
        let trace = log_filter(&global(2, false), None).to_string();
        assert!(trace.contains("trace"), "{trace}");
        assert!(trace.contains("rmcp=info"), "{trace}");
        let debug = log_filter(&global(1, false), None).to_string();
        assert!(debug.contains("rmcp=info"), "{debug}");
        let from_environment = log_filter(&global(0, false), Some("debug")).to_string();
        assert!(from_environment.contains("rmcp=info"), "{from_environment}");
        let composed = log_filter(&global(1, false), Some("rmcp=debug")).to_string();
        assert!(composed.contains("rmcp=debug"));
        assert!(!composed.contains("rmcp=info"), "{composed}");
        assert!(composed.contains("ownpg=debug"));
        let quiet = log_filter(&global(0, true), Some("info")).to_string();
        assert!(quiet.contains("ownpg=error"));
    }

    #[test]
    fn rotated_log_files_keep_the_extension_as_a_suffix() {
        assert_eq!(
            rolled_file_name(Path::new("/var/log/ownpg.log")),
            ("ownpg".to_owned(), Some("log".to_owned()))
        );
        assert_eq!(
            rolled_file_name(Path::new("server")),
            ("server".to_owned(), None)
        );
        assert_eq!(
            rolled_file_name(Path::new("/var/log/.log")),
            (".log".to_owned(), None)
        );
    }

    #[test]
    fn a_bare_log_file_name_lands_under_the_log_directory() {
        let paths = AppPaths::from_base("/c".into(), "/d".into());
        assert_eq!(
            resolve_log_path(Path::new("ownpg.log"), &paths),
            Path::new("/d/logs/ownpg.log")
        );
        let custom = paths.clone().with_log_dir("/var/log/ownpg".into());
        assert_eq!(
            resolve_log_path(Path::new("ownpg.log"), &custom),
            Path::new("/var/log/ownpg/ownpg.log")
        );
        assert_eq!(
            resolve_log_path(Path::new("/var/log/ownpg.log"), &paths),
            Path::new("/var/log/ownpg.log")
        );
        assert_eq!(
            resolve_log_path(Path::new("logs/ownpg.log"), &paths),
            Path::new("logs/ownpg.log")
        );
    }
}

#[cfg(test)]
mod trace_tests {
    use super::*;

    #[test]
    fn the_trace_endpoint_ends_at_v1_traces() {
        assert_eq!(
            trace_url("http://127.0.0.1:4318"),
            "http://127.0.0.1:4318/v1/traces"
        );
        assert_eq!(
            trace_url("http://127.0.0.1:4318/"),
            "http://127.0.0.1:4318/v1/traces"
        );
        assert_eq!(
            trace_url("http://127.0.0.1:4318/v1/traces"),
            "http://127.0.0.1:4318/v1/traces"
        );
    }

    fn outside_news() -> Vec<String> {
        let board = std::sync::Arc::new(ownpg_core::notices::NoticeBoard::in_memory());
        ownpg_core::notices::listen_to_the_process(&board);
        board
            .problems_for("ana")
            .into_iter()
            .map(|problem| format!("{} {}", problem.code, problem.is_open))
            .collect()
    }

    #[test]
    fn a_log_file_and_a_trace_collector_that_fail_are_problems_and_not_only_lines() {
        struct Full;
        impl io::Write for Full {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::StorageFull.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut file = NotedLogFile {
            appender: Full,
            has_failed: false,
        };
        assert!(file.write(b"x").is_err());
        assert!(file.write(b"x").is_err());
        ownpg_core::connect::tls::ensure_tls_provider();
        let exporter = NotedSpanExporter {
            exporter: opentelemetry_otlp::SpanExporter::builder()
                .with_http()
                .with_endpoint("http://127.0.0.1:1/v1/traces")
                .build()
                .unwrap(),
        };
        let mut sending = std::pin::pin!(exporter.export(Vec::new()));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let sent = loop {
            if let std::task::Poll::Ready(sent) = sending.as_mut().poll(&mut context) {
                break sent;
            }
        };
        assert!(sent.is_err());
        let mut news = outside_news();
        news.sort();
        assert_eq!(news, ["log_file.unwritten true", "traces.unsent true"]);
    }
}
