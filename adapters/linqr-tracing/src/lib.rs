//! Structured [`tracing`] observability bridge for LinqR [`Monitor`] hooks and [`RunReport`](linqr::RunReport) timings.
//!
//! Keeps `linqr` core dependency-free while translating query execution lifecycle
//! events (`on_start`, optional `on_progress`, `on_finish`, `on_error`, `on_cancel`)
//! into structured `tracing` events under target `"linqr"`.
//!
//! Row payloads and bound parameter values are never logged.

#![warn(missing_docs)]

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

use linqr::Monitor;
use std::sync::Arc;

/// Builder that configures a [`linqr::Monitor`] emitting structured [`tracing`] events.
#[derive(Clone, Debug)]
pub struct TracingMonitor {
    operation: Arc<str>,
    emit_progress: bool,
    kinds_only: bool,
}

impl TracingMonitor {
    /// Creates a new tracing monitor builder tagged with `operation`.
    pub fn new(operation: impl Into<String>) -> Self {
        Self {
            operation: Arc::from(operation.into()),
            emit_progress: false,
            kinds_only: false,
        }
    }

    /// Enables or disables `DEBUG`-level `linqr.progress` events during row streaming.
    pub fn with_progress_events(mut self, enabled: bool) -> Self {
        self.emit_progress = enabled;
        self
    }

    /// Emit a static error kind without formatting potentially sensitive errors.
    pub fn with_error_kinds_only(mut self, enabled: bool) -> Self {
        self.kinds_only = enabled;
        self
    }

    /// Builds a [`Monitor`] wired to emit structured `tracing` events.
    pub fn monitor(&self) -> Monitor<'static> {
        let mut monitor = Monitor::new();

        let op_start = Arc::clone(&self.operation);
        monitor = monitor.on_start(move |facts| {
            tracing::debug!(
                target: "linqr",
                event = "linqr.start",
                operation = %op_start,
                input_total = facts.input_total,
                output_total = facts.output_total,
                batch_size = facts.batch_size,
            );
        });

        if self.emit_progress {
            let op_progress = Arc::clone(&self.operation);
            monitor = monitor.on_progress(move |progress| {
                tracing::debug!(
                    target: "linqr",
                    event = "linqr.progress",
                    operation = %op_progress,
                    yielded = progress.yielded,
                    seen = progress.seen,
                    percent = progress.percent(),
                );
            });
        }

        let op_finish = Arc::clone(&self.operation);
        monitor = monitor.on_finish(move |report| {
            tracing::info!(
                target: "linqr",
                event = "linqr.finish",
                operation = %op_finish,
                yielded = report.progress.yielded,
                seen = report.progress.seen,
                input_total = report.progress.facts.input_total,
                output_total = report.progress.facts.output_total,
                opened_after_us = report.opened_after.as_micros() as u64,
                first_row_after_us = report.first_row_after.map(|d| d.as_micros() as u64),
                elapsed_us = report.elapsed.as_micros() as u64,
            );
        });

        let op_error = Arc::clone(&self.operation);
        let kinds_only = self.kinds_only;
        monitor = monitor.on_error(move |err, progress| {
            if kinds_only {
                tracing::warn!(target: "linqr", event = "linqr.error", operation = %op_error,
                    yielded = progress.yielded, seen = progress.seen, error_kind = "error");
                return;
            }
            tracing::warn!(
                target: "linqr",
                event = "linqr.error",
                operation = %op_error,
                yielded = progress.yielded,
                seen = progress.seen,
                error = %err,
            );
        });

        let op_cancel = Arc::clone(&self.operation);
        monitor = monitor.on_cancel(move |progress| {
            tracing::debug!(
                target: "linqr",
                event = "linqr.cancel",
                operation = %op_cancel,
                yielded = progress.yielded,
                seen = progress.seen,
            );
        });

        monitor
    }
}

/// Convenience constructor returning a [`Monitor`] that logs start, finish, error,
/// and cancellation lifecycle events to [`tracing`].
pub fn tracing_monitor(operation: impl Into<String>) -> Monitor<'static> {
    TracingMonitor::new(operation).monitor()
}

#[cfg(test)]
mod tests {
    use super::*;
    use linqr::prelude::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tracing::field::{Field, Visit};
    use tracing::span::{Attributes, Id, Record};
    use tracing::{Event, Metadata, Subscriber};

    #[derive(Queryable, Clone, Debug)]
    struct Item {
        id: i64,
        price: i64,
    }

    #[derive(Default)]
    struct FieldRecorder(BTreeMap<String, String>);

    impl Visit for FieldRecorder {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.insert(field.name().to_owned(), format!("{value:?}"));
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.insert(field.name().to_owned(), value.to_owned());
        }
        fn record_u64(&mut self, field: &Field, value: u64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
        fn record_i64(&mut self, field: &Field, value: i64) {
            self.0.insert(field.name().to_owned(), value.to_string());
        }
    }

    #[derive(Clone, Default)]
    struct CaptureSubscriber {
        events: Arc<Mutex<Vec<BTreeMap<String, String>>>>,
    }

    impl Subscriber for CaptureSubscriber {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == "linqr"
        }
        fn new_span(&self, _span: &Attributes<'_>) -> Id {
            Id::from_u64(1)
        }
        fn record(&self, _span: &Id, _values: &Record<'_>) {}
        fn record_follows_from(&self, _span: &Id, _follows: &Id) {}
        fn event(&self, event: &Event<'_>) {
            let mut rec = FieldRecorder::default();
            event.record(&mut rec);
            self.events.lock().unwrap().push(rec.0);
        }
        fn enter(&self, _span: &Id) {}
        fn exit(&self, _span: &Id) {}
    }

    #[test]
    fn emits_structured_start_progress_finish_error_and_cancel_events() {
        let sub = CaptureSubscriber::default();
        let events = Arc::clone(&sub.events);

        tracing::subscriber::with_default(sub, || {
            let items = vec![
                Item { id: 1, price: 10 },
                Item { id: 2, price: 0 },
                Item { id: 3, price: 30 },
            ];

            // 1. Successful query with progress events
            let mon = TracingMonitor::new("items.list")
                .with_progress_events(true)
                .monitor();
            let (got, report) = items.query(|i| i.price > 0).observe(mon).all().unwrap();
            assert_eq!(got.len(), 2);
            assert_eq!(report.progress.yielded, 2);

            // 2. Failing query (division by zero)
            let mon_err = tracing_monitor("items.div");
            let err = items
                .select(|i| 100 / i.price)
                .observe(mon_err)
                .all()
                .unwrap_err();
            assert!(!err.to_string().is_empty());

            // 3. Cancelled cursor
            let mon_cancel = tracing_monitor("items.stream");
            {
                let mut cursor = items.observe(mon_cancel).stream();
                let _ = cursor.next().unwrap();
            }
        });

        let recorded = events.lock().unwrap();
        assert!(recorded.iter().any(
            |e| e.get("event").map(String::as_str) == Some("linqr.start")
                && e.get("operation").map(String::as_str) == Some("items.list")
        ));
        assert!(recorded.iter().any(|e| e.get("event").map(String::as_str)
            == Some("linqr.finish")
            && e.get("operation").map(String::as_str) == Some("items.list")
            && e.get("yielded").map(String::as_str) == Some("2")));
        assert!(recorded.iter().any(
            |e| e.get("event").map(String::as_str) == Some("linqr.error")
                && e.get("operation").map(String::as_str) == Some("items.div")
        ));
        assert!(recorded.iter().any(|e| e.get("event").map(String::as_str)
            == Some("linqr.cancel")
            && e.get("operation").map(String::as_str) == Some("items.stream")));
    }

    #[test]
    fn wire_telemetry_never_formats_rows_or_denial_details() {
        use linqr::guard::{AccessDecision, ColumnUsage, Guard, GuardContributor, Permit, Veil};
        use linqr::ir::ColumnDef;
        use linqr_wire::{Questions, WireLimits, WireQuery, WireResponse};
        const SECRET: &str = "sentinel-never-trace";
        #[derive(Clone, Queryable)]
        struct Message {
            id: i64,
            body: String,
        }
        struct Privacy(bool);
        impl GuardContributor<()> for Privacy {
            fn check_column(&self, c: &ColumnDef, _: ColumnUsage, _: &()) -> AccessDecision {
                if self.0 && c.path == ["body"] {
                    AccessDecision::Deny(SECRET.into())
                } else {
                    AccessDecision::Abstain
                }
            }
            fn veil(&self, c: &ColumnDef, _: &()) -> Option<Veil<()>> {
                if c.path == ["body"] {
                    Some(|_, _| "masked".into())
                } else {
                    None
                }
            }
        }
        let sub = CaptureSubscriber::default();
        let events = Arc::clone(&sub.events);
        tracing::subscriber::with_default(sub, || {
            let rows = vec![Message {
                id: 1,
                body: SECRET.into(),
            }];
            let query: WireQuery =
                serde_json::from_value(serde_json::json!({"select":["body"]})).unwrap();
            let prepared = Permit::<Message>::unrestricted()
                .answers(WireLimits::default())
                .compile(&query)
                .unwrap();
            let monitor = || {
                TracingMonitor::new("op")
                    .with_progress_events(true)
                    .with_error_kinds_only(true)
                    .monitor()
            };
            let (answer, _) = rows.observe(monitor()).ask(&prepared).unwrap();
            assert!(matches!(answer,WireResponse::Rows(r) if r[0]["body"]==SECRET));
            for deny in [false, true] {
                let permit =
                    Permit::from_guard(Guard::allow_unclassified().with(Privacy(deny)), ());
                let result = rows.under(&permit).observe(monitor()).ask(&prepared);
                if deny {
                    assert_eq!(result.unwrap_err().kind_label(), "access_denied");
                } else {
                    assert!(
                        matches!(result.unwrap().0,WireResponse::Rows(r) if r[0]["body"]=="masked")
                    );
                }
            }
        });
        let events = events.lock().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|e| e["event"] == "linqr.finish")
                .count(),
            2
        );
        assert!(events.iter().any(|e| e["event"] == "linqr.error"
            && e["error_kind"] == "error"
            && !e.contains_key("error")));
        assert!(!format!("{events:?}").contains(SECRET));
    }
}
