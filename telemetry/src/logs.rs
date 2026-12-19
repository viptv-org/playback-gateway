//! Bridge selected `tracing` events into OpenTelemetry logs. URL-like values and
//! credentials are redacted before export; the local stdout log remains lossless.
use crate::CURRENT;
use opentelemetry::{
    logs::{AnyValue, LogRecord, Logger, Severity},
    trace::TraceContextExt,
    Key,
};
use opentelemetry_sdk::logs::SdkLogger;
use std::{fmt, time::SystemTime};
use tracing::{
    field::{Field, Visit},
    Event, Level, Subscriber,
};
use tracing_subscriber::{
    layer::{Context, Layer},
    registry::LookupSpan,
};

#[derive(Clone)]
pub struct LogLayer {
    pub(crate) logger: SdkLogger,
}

impl LogLayer {
    fn emit(&self, event: &Event<'_>) {
        let metadata = event.metadata();
        let mut fields = Fields::default();
        event.record(&mut fields);
        let mut log = self.logger.create_log_record();
        let now = SystemTime::now();
        log.set_timestamp(now);
        log.set_observed_timestamp(now);
        log.set_event_name("tracing.event");
        log.set_target(metadata.target().to_owned());
        log.set_severity_text(metadata.level().as_str());
        log.set_severity_number(match *metadata.level() {
            Level::TRACE => Severity::Trace,
            Level::DEBUG => Severity::Debug,
            Level::INFO => Severity::Info,
            Level::WARN => Severity::Warn,
            Level::ERROR => Severity::Error,
        });
        log.set_body(AnyValue::from(
            fields
                .message
                .unwrap_or_else(|| metadata.name().to_owned()),
        ));
        log.add_attribute("log.target", metadata.target().to_owned());
        log.add_attribute("log.level", metadata.level().as_str());
        for (key, value) in fields.attributes {
            log.add_attribute(key, value);
        }
        if let Ok(context) = CURRENT.try_with(|current| current.context.clone()) {
            let span = context.span();
            let scope = span.span_context();
            if scope.is_valid() {
                log.set_trace_context(
                    scope.trace_id(),
                    scope.span_id(),
                    Some(scope.trace_flags()),
                );
            }
        }
        self.logger.emit(log);
    }
}

impl<S> Layer<S> for LogLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        self.emit(event);
    }
}

#[derive(Default)]
struct Fields {
    message: Option<String>,
    attributes: Vec<(Key, AnyValue)>,
}

impl Fields {
    fn add(&mut self, field: &Field, value: String) {
        let value = safe_text(&value);
        if field.name() == "message" {
            self.message = Some(value);
        } else {
            self.attributes
                .push((Key::new(field.name().to_owned()), AnyValue::from(value)));
        }
    }
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.add(field, format!("{value:?}"));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.add(field, value.to_owned());
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.add(field, value.to_string());
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.add(field, value.to_string());
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.add(field, value.to_string());
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.add(field, value.to_string());
    }
}

pub(crate) fn safe_text(text: &str) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        let clean = if word.contains("://")
            || word.contains('=')
            || word.contains("Bearer ")
            || word.contains("/media/")
            || word.starts_with('/')
        {
            "<redacted>"
        } else if word.len() > 256 {
            &word[..256]
        } else {
            word
        };
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(clean);
        if out.len() >= 512 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn redacts_urls_and_tokens_but_keeps_the_symptom() {
        let text = safe_text("upstream https://private.example/a.mkv?token=secret returned HTTP 403");
        assert!(text.contains("upstream"));
        assert!(text.contains("returned HTTP 403"));
        assert!(!text.contains("private.example"));
        assert!(!text.contains("secret"));
    }
}
