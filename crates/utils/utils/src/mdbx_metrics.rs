use std::fmt;

use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id},
};
use tracing_subscriber::{Layer, layer::Context, registry::LookupSpan};

pub const MDBX_RW_TX_LOCK_STALLS_TOTAL: &str = "libmdbx.rw_tx_lock_stalls_total";

/// Histogram name for libmdbx writer-tx acquisition latency (seconds),
/// labelled by `scope` for the consensus, cache, submodule, and EVM databases.
///
/// Bucket boundaries come from the global prometheus recorder's defaults;
/// per-metric tuning would require configuring the recorder at install time,
/// not via the [`metrics::describe_histogram!`] macro.
pub const DB_TX_MUT_ACQUIRE_DURATION_SECONDS: &str = "db.tx_mut_acquire_duration_seconds";

/// Histogram name for time spent waiting on a per-environment MDBX writer
/// gate (seconds), labelled by `call_site`. Recorded before `begin_rw_txn` so
/// residual MDBX Busy sleeps (250 ms) are not conflated with app-level
/// queueing. Environments are not distinguished by label; `call_site` is the
/// operator's handle on who queued (submodule writers use the plain
/// `update_eyre` site).
pub const DB_WRITER_GATE_WAIT_SECONDS: &str = "db.writer_gate_wait_seconds";

/// Span field name read by [`MdbxLockMetricsLayer`] to attribute a stall to a
/// particular database. Callers should set this field on a parent span using
/// one of the `DB_SCOPE_*` constants below.
pub const DB_SCOPE_FIELD: &str = "db_scope";

/// Canonical scope label for the Irys consensus database.
pub const DB_SCOPE_IRYS_CONSENSUS: &str = "irys-consensus";

/// Canonical scope label for the Irys cache database (sibling MDBX env
/// holding cache tables such as `CachedChunks` and `IngressProofs`).
pub const DB_SCOPE_IRYS_CACHE: &str = "irys-cache";

/// Canonical scope label for the per-partition Irys submodule databases.
/// Each storage submodule owns its own MDBX env; this label is shared across
/// all of them since the metrics layer's `scope` label is a finite vocabulary.
pub const DB_SCOPE_IRYS_SUBMODULE: &str = "irys-submodule";

/// Canonical scope label for the Reth EVM database.
pub const DB_SCOPE_RETH_EVM: &str = "reth-evm";

/// Fallback scope used when no parent span carries [`DB_SCOPE_FIELD`].
pub const DB_SCOPE_UNKNOWN: &str = "unknown";

/// Span name used by callers to wrap rw-tx acquisitions for stall attribution.
/// Must be paired with a `db_scope` field set to one of the `DB_SCOPE_*` constants.
pub const MDBX_RW_TX_SPAN: &str = "mdbx_rw_tx";

const LIBMDBX_TARGET: &str = "libmdbx";
/// Prefix matched against `target="libmdbx"` WARN messages to recognise
/// writer-lock stalls. Matched with `starts_with` so trailing punctuation,
/// retry counters, or future suffix changes in the upstream wording don't
/// silently drop the counter to zero.
const RW_TX_LOCK_STALL_MESSAGE: &str = "Process stalled, awaiting read-write transaction lock";

/// Tracing [`Layer`] that converts upstream `target="libmdbx"` writer-lock
/// stall warnings into a [`metrics`] counter, attributed to a database scope
/// pulled from the active span context.
///
/// MDBX raises `MDBX_BUSY` from the C library boundary, so the warn event
/// itself carries no DB identity. Callers wrap their `Database::tx_mut` /
/// `Database::update` entrypoints in a span carrying the [`DB_SCOPE_FIELD`]
/// field; this layer reads that field on span creation, stashes it in the
/// span's extensions, and looks it up when the warn event fires. Stalls
/// emitted outside any such span are tagged [`DB_SCOPE_UNKNOWN`].
#[derive(Debug)]
pub struct MdbxLockMetricsLayer;

#[must_use]
pub const fn mdbx_lock_metrics_layer() -> MdbxLockMetricsLayer {
    MdbxLockMetricsLayer
}

pub(crate) fn describe_mdbx_metrics() {
    metrics::describe_counter!(
        MDBX_RW_TX_LOCK_STALLS_TOTAL,
        "libmdbx read-write transaction lock stall warnings, attributed by db_scope"
    );
    metrics::describe_histogram!(
        DB_TX_MUT_ACQUIRE_DURATION_SECONDS,
        metrics::Unit::Seconds,
        "Time spent acquiring a libmdbx writer transaction via begin_rw_txn, attributed by scope. Both successful and failed acquires are recorded so genuinely-slow-then-failed waits are visible."
    );
    metrics::describe_histogram!(
        DB_WRITER_GATE_WAIT_SECONDS,
        metrics::Unit::Seconds,
        "Time spent waiting on a per-environment MDBX writer gate before begin_rw_txn, attributed by call_site."
    );
}

#[derive(Debug, Clone, Copy)]
struct DbScopeExt(&'static str);

impl<S> Layer<S> for MdbxLockMetricsLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let mut visitor = DbScopeFieldVisitor::default();
        attrs.record(&mut visitor);
        if let Some(scope) = visitor.scope
            && let Some(span) = ctx.span(id)
        {
            span.extensions_mut().insert(DbScopeExt(scope));
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if !is_mdbx_rw_tx_lock_stall(event) {
            return;
        }
        let scope = lookup_db_scope(event, &ctx).unwrap_or(DB_SCOPE_UNKNOWN);
        record_mdbx_rw_tx_lock_stall(scope);
    }
}

fn lookup_db_scope<S>(event: &Event<'_>, ctx: &Context<'_, S>) -> Option<&'static str>
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    // Iterate leaf-to-root so the innermost db_scope wins on nested spans.
    ctx.event_scope(event)?
        .find_map(|span| span.extensions().get::<DbScopeExt>().map(|ext| ext.0))
}

fn record_mdbx_rw_tx_lock_stall(scope: &'static str) {
    metrics::counter!(MDBX_RW_TX_LOCK_STALLS_TOTAL, "scope" => scope).increment(1);
}

fn is_mdbx_rw_tx_lock_stall(event: &Event<'_>) -> bool {
    let metadata = event.metadata();
    if metadata.target() != LIBMDBX_TARGET || *metadata.level() != Level::WARN {
        return false;
    }

    let mut visitor = LockStallMessageVisitor::default();
    event.record(&mut visitor);
    visitor.matched
}

#[derive(Default)]
struct LockStallMessageVisitor {
    matched: bool,
}

impl Visit for LockStallMessageVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.matched = is_lock_stall_message(value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.matched = debug_message_matches(value);
        }
    }
}

fn is_lock_stall_message(value: &str) -> bool {
    value.starts_with(RW_TX_LOCK_STALL_MESSAGE)
}

fn debug_message_matches(value: &dyn fmt::Debug) -> bool {
    let formatted = format!("{value:?}");
    // Some recording paths route &str through Debug, which surrounds the
    // value with quotes. Strip a single matching pair before matching.
    let trimmed = formatted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&formatted);
    is_lock_stall_message(trimmed)
}

#[derive(Default)]
struct DbScopeFieldVisitor {
    scope: Option<&'static str>,
}

impl Visit for DbScopeFieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == DB_SCOPE_FIELD {
            self.scope = canonical_scope(value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() != DB_SCOPE_FIELD {
            return;
        }
        // Some recording paths route &str through Debug, which surrounds the
        // value with quotes. Strip a single matching pair before canonicalising.
        let formatted = format!("{value:?}");
        let trimmed = formatted
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&formatted);
        self.scope = canonical_scope(trimmed);
    }
}

fn canonical_scope(value: &str) -> Option<&'static str> {
    match value {
        DB_SCOPE_IRYS_CONSENSUS => Some(DB_SCOPE_IRYS_CONSENSUS),
        DB_SCOPE_IRYS_CACHE => Some(DB_SCOPE_IRYS_CACHE),
        DB_SCOPE_IRYS_SUBMODULE => Some(DB_SCOPE_IRYS_SUBMODULE),
        DB_SCOPE_RETH_EVM => Some(DB_SCOPE_RETH_EVM),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };

    use metrics::{
        Counter, Gauge, Histogram, Key, KeyName, Metadata, Recorder, SharedString, Unit,
    };
    use tracing::info_span;
    use tracing_subscriber::{Registry, layer::SubscriberExt as _};

    use super::*;

    #[test]
    fn layer_counts_only_libmdbx_rw_lock_stall_warnings() {
        let recorder = StallCounterRecorder::default();
        let subscriber = Registry::default().with(mdbx_lock_metrics_layer());

        metrics::with_local_recorder(&recorder, || {
            describe_mdbx_metrics();
            metrics::counter!("unrelated.counter").increment(1);
            metrics::describe_gauge!("unrelated.gauge", "desc");
            metrics::gauge!("unrelated.gauge").set(1.0);
            metrics::histogram!(DB_TX_MUT_ACQUIRE_DURATION_SECONDS).record(0.01);

            tracing::subscriber::with_default(subscriber, || {
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock"
                );
                // Future suffix variants — prefix match keeps these counted.
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock!"
                );
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock (retry 1)"
                );
                // Debug-formatted &str exercises quoted Debug stripping in debug_message_matches.
                tracing::warn!(
                    target: "libmdbx",
                    message = ?"Process stalled, awaiting read-write transaction lock."
                );
                // Explicit &str `message` fields exercise Visit::record_str.
                tracing::warn!(
                    target: "libmdbx",
                    message = "Process stalled, awaiting read-write transaction lock."
                );
                tracing::warn!(
                    target: "libmdbx",
                    other = "ignored",
                    message = "Process stalled, awaiting read-write transaction lock"
                );
                tracing::warn!(target: "libmdbx", message = "unrelated");
                tracing::warn!(target: "libmdbx", "unrelated warning");
                tracing::info!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
                tracing::warn!(
                    target: "irys",
                    "Process stalled, awaiting read-write transaction lock."
                );
            });
        });

        assert_eq!(
            recorder.described_counters.lock().unwrap().as_slice(),
            &[MDBX_RW_TX_LOCK_STALLS_TOTAL]
        );
        assert_eq!(
            recorder.described_histograms.lock().unwrap().as_slice(),
            &[
                (
                    DB_TX_MUT_ACQUIRE_DURATION_SECONDS.to_string(),
                    Some(Unit::Seconds)
                ),
                (DB_WRITER_GATE_WAIT_SECONDS.to_string(), Some(Unit::Seconds)),
            ]
        );

        // No parent span carries db_scope → counter increments under "unknown".
        assert_eq!(recorder.scope_count(DB_SCOPE_UNKNOWN), 7);
        assert_eq!(recorder.scope_count(DB_SCOPE_IRYS_CONSENSUS), 0);
        assert_eq!(recorder.scope_count(DB_SCOPE_RETH_EVM), 0);
    }

    #[test]
    fn layer_attributes_consensus_db_stalls_via_span_field() {
        let recorder = StallCounterRecorder::default();
        let subscriber = Registry::default().with(mdbx_lock_metrics_layer());

        metrics::with_local_recorder(&recorder, || {
            tracing::subscriber::with_default(subscriber, || {
                let span = info_span!("op", db_scope = DB_SCOPE_IRYS_CONSENSUS);
                let _enter = span.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
                drop(_enter);

                // Debug-formatted (&str with quotes) and non-db_scope field exercise Visit::record_debug.
                let debug_span =
                    info_span!("op_dbg", db_scope = ?DB_SCOPE_IRYS_CONSENSUS, extra = ?42_u32);
                let _enter_dbg = debug_span.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
                drop(_enter_dbg);

                // Display-formatted (unquoted) also routes through Visit::record_debug.
                let display_span = info_span!("op_disp", db_scope = %DB_SCOPE_IRYS_CONSENSUS);
                let _enter_disp = display_span.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
            });
        });

        assert_eq!(recorder.scope_count(DB_SCOPE_IRYS_CONSENSUS), 3);
        assert_eq!(recorder.scope_count(DB_SCOPE_UNKNOWN), 0);
    }

    #[test]
    fn layer_attributes_cache_db_stalls_via_span_field() {
        let recorder = StallCounterRecorder::default();
        let subscriber = Registry::default().with(mdbx_lock_metrics_layer());

        metrics::with_local_recorder(&recorder, || {
            tracing::subscriber::with_default(subscriber, || {
                let span = info_span!("op", db_scope = DB_SCOPE_IRYS_CACHE);
                let _enter = span.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
            });
        });

        assert_eq!(recorder.scope_count(DB_SCOPE_IRYS_CACHE), 1);
        assert_eq!(recorder.scope_count(DB_SCOPE_UNKNOWN), 0);
    }

    #[test]
    fn layer_attributes_submodule_db_stalls_via_span_field() {
        let recorder = StallCounterRecorder::default();
        let subscriber = Registry::default().with(mdbx_lock_metrics_layer());

        metrics::with_local_recorder(&recorder, || {
            tracing::subscriber::with_default(subscriber, || {
                let span = info_span!("op", db_scope = DB_SCOPE_IRYS_SUBMODULE);
                let _enter = span.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
            });
        });

        assert_eq!(recorder.scope_count(DB_SCOPE_IRYS_SUBMODULE), 1);
        assert_eq!(recorder.scope_count(DB_SCOPE_UNKNOWN), 0);
    }

    #[test]
    fn layer_attributes_evm_db_stalls_via_span_field() {
        let recorder = StallCounterRecorder::default();
        let subscriber = Registry::default().with(mdbx_lock_metrics_layer());

        metrics::with_local_recorder(&recorder, || {
            tracing::subscriber::with_default(subscriber, || {
                let span = info_span!("op", db_scope = DB_SCOPE_RETH_EVM);
                let _enter = span.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
            });
        });

        assert_eq!(recorder.scope_count(DB_SCOPE_RETH_EVM), 1);
        assert_eq!(recorder.scope_count(DB_SCOPE_UNKNOWN), 0);
    }

    #[test]
    fn layer_innermost_span_wins_when_nested() {
        let recorder = StallCounterRecorder::default();
        let subscriber = Registry::default().with(mdbx_lock_metrics_layer());

        metrics::with_local_recorder(&recorder, || {
            tracing::subscriber::with_default(subscriber, || {
                let outer = info_span!("outer", db_scope = DB_SCOPE_IRYS_CONSENSUS);
                let _outer = outer.enter();
                let inner = info_span!("inner", db_scope = DB_SCOPE_RETH_EVM);
                let _inner = inner.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
            });
        });

        assert_eq!(recorder.scope_count(DB_SCOPE_RETH_EVM), 1);
        assert_eq!(recorder.scope_count(DB_SCOPE_IRYS_CONSENSUS), 0);

        // Exercise shutdown helpers cleanly without aborting the process.
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;

        let timestamp = crate::shutdown::format_panic_timestamp();
        assert!(timestamp.ends_with('Z'));

        let sink_subscriber =
            Registry::default().with(tracing_subscriber::fmt::layer().with_writer(std::io::sink));
        tracing::subscriber::with_default(sink_subscriber, || {
            crate::shutdown::log_panic_details(
                &timestamp,
                "boom\nline 2",
                Some(("src/lib.rs", 12, 3)),
            );
            crate::shutdown::log_panic_details(&timestamp, "no location panic", None);

            let timed_out = Arc::new(AtomicBool::new(false));
            let timed_out_clone = Arc::clone(&timed_out);
            let handle = crate::shutdown::spawn_shutdown_watchdog_with(
                Duration::from_millis(1),
                irys_types::ShutdownReason::ServiceExited,
                move || {
                    timed_out_clone.store(true, Ordering::SeqCst);
                },
            );
            handle.join().expect("watchdog thread should complete");
            assert!(timed_out.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn layer_ignores_unrecognised_scope_values() {
        let recorder = StallCounterRecorder::default();
        let subscriber = Registry::default().with(mdbx_lock_metrics_layer());

        metrics::with_local_recorder(&recorder, || {
            tracing::subscriber::with_default(subscriber, || {
                let span = info_span!("op", db_scope = "made-up-scope");
                let _enter = span.enter();
                tracing::warn!(
                    target: "libmdbx",
                    "Process stalled, awaiting read-write transaction lock."
                );
            });
        });

        // Unknown scope values are not stored, so the event falls back to UNKNOWN.
        assert_eq!(recorder.scope_count(DB_SCOPE_UNKNOWN), 1);

        // Exercise crate-root and listener helpers.
        use crate::ElapsedMs as _;

        crate::install_metrics_recorder();
        crate::install_metrics_recorder();

        let started = std::time::Instant::now();
        assert!(started.elapsed_ms() >= 0.0);

        let _default_layer = Registry::default().with(crate::make_fmt_layer());
        let _json_layer = Registry::default().with(crate::make_fmt_layer_for(Some("json")));
        let _json_upper = Registry::default().with(crate::make_fmt_layer_for(Some("JSON")));
        let _text_layer = Registry::default().with(crate::make_fmt_layer_for(Some("text")));
        let _none_layer = Registry::default().with(crate::make_fmt_layer_for(None));

        #[cfg(not(feature = "telemetry"))]
        {
            crate::init_telemetry().expect("telemetry stub init should succeed");
            crate::flush_telemetry().expect("telemetry stub flush should succeed");
        }

        let listener =
            crate::listener::create_listener("127.0.0.1:0".parse().expect("valid loopback addr"))
                .expect("ephemeral loopback listener should bind");
        assert!(listener.local_addr().expect("local addr").port() > 0);
    }

    #[derive(Default, Clone)]
    struct StallCounterRecorder {
        counters: Arc<Mutex<HashMap<String, Arc<AtomicU64>>>>,
        described_counters: Arc<Mutex<Vec<String>>>,
        described_histograms: Arc<Mutex<Vec<(String, Option<Unit>)>>>,
    }

    impl StallCounterRecorder {
        fn scope_count(&self, scope: &str) -> u64 {
            let counters = self.counters.lock().expect("counters mutex poisoned");
            counters
                .get(scope)
                .map(|c| c.load(Ordering::Acquire))
                .unwrap_or(0)
        }

        fn counter_for(&self, scope: &str) -> Arc<AtomicU64> {
            let mut counters = self.counters.lock().expect("counters mutex poisoned");
            Arc::clone(
                // clone: Arc handle to the per-scope counter storage; cheaply cloned to share between recorder and assertions
                counters
                    .entry(scope.to_string())
                    .or_insert_with(|| Arc::new(AtomicU64::new(0))),
            )
        }
    }

    impl Recorder for StallCounterRecorder {
        fn describe_counter(&self, key: KeyName, _unit: Option<Unit>, _description: SharedString) {
            self.described_counters
                .lock()
                .expect("described_counters mutex poisoned")
                .push(key.as_str().to_string());
        }

        fn describe_gauge(&self, _key: KeyName, _unit: Option<Unit>, _description: SharedString) {}

        fn describe_histogram(&self, key: KeyName, unit: Option<Unit>, _description: SharedString) {
            self.described_histograms
                .lock()
                .expect("described_histograms mutex poisoned")
                .push((key.as_str().to_string(), unit));
        }

        fn register_counter(&self, key: &Key, _metadata: &Metadata<'_>) -> Counter {
            if key.name() != MDBX_RW_TX_LOCK_STALLS_TOTAL {
                return Counter::noop();
            }
            let scope = key
                .labels()
                .find(|l| l.key() == "scope")
                .map(|l| l.value().to_string())
                .unwrap_or_default();
            Counter::from_arc(self.counter_for(&scope))
        }

        fn register_gauge(&self, _key: &Key, _metadata: &Metadata<'_>) -> Gauge {
            Gauge::noop()
        }

        fn register_histogram(&self, _key: &Key, _metadata: &Metadata<'_>) -> Histogram {
            Histogram::noop()
        }
    }
}
