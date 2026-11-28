use std::{ascii::escape_default, sync::OnceLock};

use anyhow::bail;
use opentelemetry::{
    logs::{LogRecord, Logger, LoggerProvider},
    trace::TraceContextExt,
};
use opentelemetry_otlp::WithHttpConfig;
use opentelemetry_sdk::{
    Resource,
    logs::{
        BatchConfigBuilder, SdkLogRecord, SdkLogger,
        log_processor_with_async_runtime::BatchLogProcessor,
    },
    resource::{EnvResourceDetector, ResourceDetector, TelemetryResourceDetector},
    runtime::Tokio,
};
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::{
    detector::SpinResourceDetector,
    env::{self, OtlpProtocol, otel_logs_enabled},
};

static LOGGER: OnceLock<SdkLogger> = OnceLock::new();

/// Handle an application log. Has the potential to both forward the log to OTel and to emit it as a
/// tracing event.
pub fn handle_app_log(buf: &[u8], component_id: &str) {
    app_log_to_otel(buf, component_id);
    app_log_to_tracing_event(buf);
}

/// Forward the app log to OTel.
fn app_log_to_otel(buf: &[u8], component_id: &str) {
    if !otel_logs_enabled() {
        return;
    }

    if let Some(logger) = LOGGER.get() {
        logger.emit(app_log_record(logger, buf, component_id));
    } else {
        tracing::trace!("OTel logger not initialized, failed to log");
    }
}

fn app_log_record(logger: &SdkLogger, buf: &[u8], component_id: &str) -> SdkLogRecord {
    let mut record = logger.create_log_record();
    if let Ok(s) = std::str::from_utf8(buf) {
        record.set_body(s.to_string().into());
    } else {
        record.set_body(escape_non_utf8_buf(buf).into());
        record.add_attribute("app_log_non_utf8", true);
    }
    record.add_attribute("component_id", component_id.to_string());
    record.set_timestamp(std::time::SystemTime::now());

    // Spin uses tracing spans, which are not attached to OTel's thread-local
    // Context::current(). Resolve the context at each write: a stateful
    // component's stdout is shared by requests belonging to different traces.
    let context = tracing::Span::current().context();
    let span = context.span();
    let span_context = span.span_context();
    if span_context.is_valid() {
        record.set_trace_context(
            span_context.trace_id(),
            span_context.span_id(),
            Some(span_context.trace_flags()),
        );
    }
    record
}

/// Takes a Spin application log and emits it as a tracing event. This acts as a compatibility layer
/// to easily get Spin app logs as events in our OTel traces.
fn app_log_to_tracing_event(buf: &[u8]) {
    static CELL: OnceLock<bool> = OnceLock::new();
    if *CELL.get_or_init(env::spin_disable_log_to_tracing) {
        return;
    }

    if let Ok(s) = std::str::from_utf8(buf) {
        tracing::info!(app_log = s);
    } else {
        tracing::info!(app_log_non_utf8 = escape_non_utf8_buf(buf));
    }
}

fn escape_non_utf8_buf(buf: &[u8]) -> String {
    buf.iter()
        .take(50)
        .map(|&x| escape_default(x).to_string())
        .collect::<String>()
}

/// Initialize the OTel logging backend.
pub(crate) fn init_otel_logging_backend(spin_version: String) -> anyhow::Result<()> {
    let resource = Resource::builder()
        .with_detectors(&[
            // Set service.name from env OTEL_SERVICE_NAME > env OTEL_RESOURCE_ATTRIBUTES > spin
            // Set service.version from Spin metadata
            Box::new(SpinResourceDetector::new(spin_version)) as Box<dyn ResourceDetector>,
            // Sets fields from env OTEL_RESOURCE_ATTRIBUTES
            Box::new(EnvResourceDetector::new()),
            // Sets telemetry.sdk{name, language, version}
            Box::new(TelemetryResourceDetector),
        ])
        .build();

    // This will configure the exporter based on the OTEL_EXPORTER_* environment variables. We
    // currently default to using the HTTP exporter but in the future we could select off of the
    // combination of OTEL_EXPORTER_OTLP_PROTOCOL and OTEL_EXPORTER_OTLP_LOGS_PROTOCOL to
    // determine whether we should use http/protobuf or grpc.
    let exporter = match OtlpProtocol::logs_protocol_from_env() {
        OtlpProtocol::Grpc => opentelemetry_otlp::LogExporter::builder()
            .with_tonic()
            .build()?,
        OtlpProtocol::HttpProtobuf => opentelemetry_otlp::LogExporter::builder()
            .with_http()
            .with_http_client(crate::rustls_reqwest_client()?)
            .build()?,
        OtlpProtocol::HttpJson => bail!("http/json OTLP protocol is not supported"),
    };

    let provider = opentelemetry_sdk::logs::SdkLoggerProvider::builder()
        .with_resource(resource)
        .with_log_processor(
            BatchLogProcessor::builder(exporter, Tokio)
                .with_batch_config(BatchConfigBuilder::default().build())
                .build(),
        )
        .build();

    let _ = LOGGER.set(provider.logger("spin"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::TracerProvider;
    use opentelemetry_sdk::{logs::SdkLoggerProvider, trace::SdkTracerProvider};
    use tracing_subscriber::prelude::*;

    #[test]
    fn guest_logs_follow_the_current_request_span_on_each_write() {
        let provider = SdkTracerProvider::builder().build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let logger_provider = SdkLoggerProvider::builder().build();
        let logger = logger_provider.logger("test");

        tracing::subscriber::with_default(subscriber, || {
            let first = tracing::info_span!("first request");
            let second = tracing::info_span!("second request");
            let first_context = first.context();
            let second_context = second.context();
            assert_ne!(
                first_context.span().span_context().trace_id(),
                second_context.span().span_context().trace_id()
            );
            // A stateful component keeps the same stdio writer while requests
            // from distinct traces alternate. Neither request's context may
            // be cached on that writer or inherited by an unrelated log.
            for (span, context, bytes) in [
                (&first, &first_context, b"first".as_slice()),
                (&second, &second_context, b"\xff".as_slice()),
                (&first, &first_context, b"first again".as_slice()),
            ] {
                let _entered = span.enter();
                // tracing-opentelemetry does not attach this context to OTel's
                // thread local, which is why the SDK's implicit lookup failed.
                assert!(!opentelemetry::Context::current().has_active_span());
                let record = app_log_record(&logger, bytes, "kernel");
                let actual = record.trace_context().expect("request context");
                let expected = context.span();
                let expected = expected.span_context();
                assert_eq!(actual.trace_id, expected.trace_id());
                assert_eq!(actual.span_id, expected.span_id());
                assert_eq!(actual.trace_flags, Some(expected.trace_flags()));
                assert!(record.attributes_iter().any(|(key, value)| {
                    key.as_str() == "component_id" && *value == "kernel".into()
                }));
            }
            let untraced = app_log_record(&logger, b"outside a request", "kernel");
            assert!(untraced.trace_context().is_none());
        });
    }
}
