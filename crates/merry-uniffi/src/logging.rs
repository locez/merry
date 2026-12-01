//! Optional, idempotent host log sink bridging `tracing` diagnostics without
//! installing a global stdout subscriber.

use std::{
    fmt::{self, Write as _},
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
};
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};

/// Severity level for forwarded Merry diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, uniffi::Enum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    fn matches(self, level: &Level) -> bool {
        let event_level = Self::from_tracing(level);
        event_level <= self
    }

    const fn from_tracing(level: &Level) -> Self {
        match *level {
            Level::ERROR => Self::Error,
            Level::WARN => Self::Warn,
            Level::INFO => Self::Info,
            Level::DEBUG => Self::Debug,
            Level::TRACE => Self::Trace,
        }
    }
}

/// Structured diagnostic log event delivered to a host log sink.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LogRecord {
    pub level: LogLevel,
    pub target: String,
    pub message: String,
}

/// Foreign callback interface receiving forwarded Merry `tracing` events.
#[uniffi::export(with_foreign)]
pub trait HostLogSink: Send + Sync {
    /// Delivers a formatted log record. Must be non-blocking.
    fn on_log(&self, record: LogRecord);
}

struct ActiveLogSink {
    max_level: LogLevel,
    sink: Arc<dyn HostLogSink>,
}

static LOG_SINK: OnceLock<RwLock<Option<ActiveLogSink>>> = OnceLock::new();
static SUBSCRIBER_INSTALLED: OnceLock<()> = OnceLock::new();
static NEXT_SPAN_ID: AtomicU64 = AtomicU64::new(1);

fn sink_slot() -> &'static RwLock<Option<ActiveLogSink>> {
    LOG_SINK.get_or_init(|| RwLock::new(None))
}

/// Installs, replaces, or clears (`sink = None`) the host log sink.
///
/// The underlying global `tracing` subscriber is registered at most once per
/// process; subsequent calls atomically swap the active sink and level filter.
#[uniffi::export]
pub fn install_log_sink(level: LogLevel, sink: Option<Arc<dyn HostLogSink>>) {
    let next = sink.map(|sink| ActiveLogSink {
        max_level: level,
        sink,
    });
    if let Ok(mut guard) = sink_slot().write() {
        *guard = next;
    }
    SUBSCRIBER_INSTALLED.get_or_init(|| {
        let _ = tracing::subscriber::set_global_default(HostLogSubscriber);
    });
}

struct HostLogSubscriber;

impl Subscriber for HostLogSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        sink_slot()
            .read()
            .ok()
            .and_then(|guard| {
                guard
                    .as_ref()
                    .map(|active| active.max_level.matches(metadata.level()))
            })
            .unwrap_or(false)
    }

    fn new_span(&self, _span: &Attributes<'_>) -> Id {
        let raw = NEXT_SPAN_ID.fetch_add(1, Ordering::Relaxed);
        Id::from_u64(raw.max(1))
    }

    fn record(&self, _span: &Id, _values: &Record<'_>) {}

    fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let active_sink = sink_slot().read().ok().and_then(|guard| {
            guard.as_ref().and_then(|active| {
                active
                    .max_level
                    .matches(event.metadata().level())
                    .then(|| Arc::clone(&active.sink))
            })
        });
        let Some(sink) = active_sink else {
            return;
        };
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        sink.on_log(LogRecord {
            level: LogLevel::from_tracing(event.metadata().level()),
            target: event.metadata().target().to_owned(),
            message: visitor.finish(),
        });
    }

    fn enter(&self, _span: &Id) {}

    fn exit(&self, _span: &Id) {}
}

#[derive(Default)]
struct MessageVisitor {
    message: Option<String>,
    fields: String,
}

impl MessageVisitor {
    fn push_field(&mut self, name: &str, value: fmt::Arguments<'_>) {
        if name == "message" {
            let mut text = String::new();
            let _ = text.write_fmt(value);
            self.message = Some(text);
            return;
        }
        if !self.fields.is_empty() {
            self.fields.push(' ');
        }
        let _ = write!(&mut self.fields, "{name}={value}");
    }

    fn finish(self) -> String {
        match (self.message, self.fields.is_empty()) {
            (Some(msg), true) => msg,
            (Some(msg), false) => format!("{msg} {}", self.fields),
            (None, true) => String::new(),
            (None, false) => self.fields,
        }
    }
}

impl Visit for MessageVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push_field(field.name(), format_args!("{value}"));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.push_field(field.name(), format_args!("{value:?}"));
    }
}
