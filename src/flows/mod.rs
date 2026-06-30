//! Flows — the `/flows` route group folded into Familiar (formerly the standalone `cascade`
//! service at flows.w33d.xyz).
//!
//! A *flow* is a named, reusable chain of [Relay](crate::relay) calls expressed in a tiny step DSL
//! (see [`engine`]): each step's output feeds the next via `{{variable}}` interpolation, so a
//! non-trivial AI task runs as one named, audited, replayable workflow. This module owns its own
//! domain rows ([`model`]), its own store seam ([`store::FlowStore`], distinct from the chat
//! [`crate::store::Store`]), the [`engine`], and the console [`handlers`]. It rides the SAME shared
//! core as chat: one [`crate::config::Config`], one [`crate::ratelimit::RateLimiter`]
//! (`state.rate`), one Relay client (`state.http`), and one Watchtower [`crate::audit::AuditSink`].
//!
//! A run NEVER fails the request when Relay errors: whatever Relay returns is captured and rendered,
//! and the run is marked `degraded` rather than surfacing a 500.

pub mod engine;
pub mod handlers;
pub mod model;
pub mod store;

/// Hard cap on how many flows the console lists.
pub const LIST_LIMIT: usize = 100;
/// Hard cap on how many recent runs the console lists.
pub const RUN_LIST_LIMIT: usize = 50;
/// Cap on a run's input length (defensive bound on prompt size).
pub const MAX_INPUT_CHARS: usize = 8000;
