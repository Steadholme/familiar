//! Domain rows: flows and runs.
//!
//! Each struct maps 1:1 to a table row (see [`crate::store`]). Field types are deliberately the
//! portable set the PostgreSQL layer uses (`String` -> TEXT, `i64` -> BIGINT), so the in-memory and
//! Postgres stores share one shape and the SQL stays FusionDB-portable.

use serde::{Deserialize, Serialize};

/// A saved flow: a named, reusable chain of steps expressed in the small text DSL (see
/// [`crate::engine`]). `steps` is the raw DSL text — one `name: prompt` per line.
#[derive(Clone, Debug)]
pub struct Flow {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Raw step DSL (one `name: prompt with {{input}} or {{prevStep}}` per line).
    pub steps: String,
    pub created_by: String,
    pub created_at: i64,
}

/// One execution of a flow against a given input.
///
/// `transcript` holds the full per-step record as a JSON array of [`StepResult`] (stored in a
/// portable TEXT column — never a JSONB column). `status` is `running` (in flight), `done` (every
/// step's Relay call succeeded), or `degraded` (Relay errored on at least one step; the run is still
/// rendered, never 500'd).
#[derive(Clone, Debug)]
pub struct Run {
    pub id: String,
    pub flow_id: String,
    pub status: String,
    pub input: String,
    /// The final step's completion (the flow's overall output).
    pub output: String,
    /// JSON-encoded `Vec<StepResult>` (the full step-by-step transcript).
    pub transcript: String,
    pub created_at: i64,
    /// `0` while running; the completion epoch-seconds once finished.
    pub finished_at: i64,
}

/// One step's record within a run's transcript: the INTERPOLATED prompt that was sent to Relay and
/// the completion that came back. `ok` is false when that step's Relay call errored (the run is then
/// `degraded`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StepResult {
    pub name: String,
    pub prompt: String,
    pub completion: String,
    pub ok: bool,
}

/// Run status string constants (kept here so the engine and handlers agree).
pub const STATUS_RUNNING: &str = "running";
pub const STATUS_DONE: &str = "done";
pub const STATUS_DEGRADED: &str = "degraded";

/// Decode a run's stored transcript JSON into step records. A malformed/empty transcript yields an
/// empty list (the run page still renders rather than erroring).
pub fn decode_transcript(transcript: &str) -> Vec<StepResult> {
    serde_json::from_str(transcript).unwrap_or_default()
}
