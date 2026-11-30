//! Operations-log stage spans.
//!
//! The daemon owns the row layer that reads these spans. The domain crate
//! cannot depend on the daemon crate, so the span names live here and the
//! daemon re-exports them.

use tracing::Span;

/// Target of the root span of one daemon operation.
pub const TARGET: &str = "hallouminate_daemon::oplog";
/// Name of a stage span under a root span of one daemon operation.
pub const STAGE_SPAN: &str = "stage";

/// Opens the stage span `name` under the current span.
///
/// The stage runs from this call until the last handle of the returned span
/// drops; the span need not be entered. The daemon row layer adds the elapsed
/// time to the stage `name` of the enclosing root span. A stage that opens
/// while another stage of the same root span is open counts toward neither the
/// row nor the open stage, so the stage durations never sum to more than the
/// operation duration.
pub fn stage(name: &'static str) -> Span {
    tracing::info_span!(target: TARGET, STAGE_SPAN, stage = name)
}
