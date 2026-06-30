//! Familiar — personal AI assistant over the sovereign LLM gateway for the HOLDFAST stack.
//!
//! Library root: defines [`AppState`], wires the routes via [`app`], and provides
//! [`build_dev_state`] (in-memory store, audit off) and [`build_state_from_env`] (env-selected
//! store + Relay client + Watchtower audit). Integration tests consume [`app`] directly via
//! `tower::oneshot`, exactly like the rest of the estate.
//!
//! Familiar sits behind a Sluice `auth=sso` route at the subdomain ROOT (`ami.w33d.xyz`); the
//! gateway forwards the path UNMODIFIED, so the routes below are the real paths. It is INTERNAL-
//! ONLY and trusts the gateway-injected `X-Auth-*` identity headers.
//!
//! Endpoints:
//! - `GET  /healthz`                            liveness (container HEALTHCHECK; no auth)
//! - `GET  /`                                   chat UI: sidebar + active thread + composer
//! - `POST /api/conversations`                  new chat (CSRF) -> 303 to `/?c={id}`
//! - `POST /api/conversations/{id}/messages`    send a message (CSRF): store, call Relay, store reply
//! - `GET  /api/conversations/{id}`             JSON history of one conversation

pub mod audit;
pub mod auth;
pub mod config;
pub mod error;
pub mod flows;
pub mod handlers;
pub mod markdown;
pub mod ratelimit;
pub mod relay;
pub mod store;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::routing::{get, post};
use axum::Router;

use crate::audit::AuditSink;
use crate::config::{env_nonempty, Config};
use crate::ratelimit::RateLimiter;
use crate::store::{InMemoryStore, PgStore, Store};

/// Shared application state. Cheap to clone (everything behind `Arc` / cloneable handles).
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<Config>,
    /// The `/chat` conversation + message store.
    pub store: Arc<dyn Store>,
    /// The `/flows` flow + run store (cascade's domain, folded in over the same DB).
    pub flows: Arc<dyn crate::flows::store::FlowStore>,
    pub rate: Arc<RateLimiter>,
    pub http: reqwest::Client,
    pub audit: AuditSink,
}

/// Build the router wiring all endpoints onto `state`.
pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(handlers::health::healthz))
        // --- /chat route group: conversations + messages ---------------------
        .route("/", get(handlers::chat::index))
        .route("/api/conversations", post(handlers::chat::create_conversation))
        .route(
            "/api/conversations/{id}",
            get(handlers::chat::conversation_json),
        )
        .route(
            "/api/conversations/{id}/messages",
            post(handlers::chat::post_message),
        )
        // --- /flows route group: flows + runs (the cascade step-DSL engine) --
        .route("/flows", get(flows::handlers::console::index))
        .route("/api/flows", post(flows::handlers::console::create_flow))
        .route("/api/flows/{id}/run", post(flows::handlers::console::run_flow))
        .route("/flows/run/{id}", get(flows::handlers::runs::view))
        .with_state(state)
}

/// Construct dev state: dev [`Config`], an empty [`InMemoryStore`], a fresh rate limiter, a reqwest
/// client, and a disabled audit sink. Used by `main`'s memory mode and the integration tests, so
/// they need no database and no Watchtower.
pub fn build_dev_state() -> AppState {
    let config = Config::dev();
    let rate = Arc::new(RateLimiter::new(
        config.rate_capacity,
        config.rate_refill_per_sec,
    ));
    AppState {
        config: Arc::new(config),
        store: Arc::new(InMemoryStore::new()),
        flows: Arc::new(crate::flows::store::InMemoryFlowStore::new()),
        rate,
        http: build_http_client(),
        audit: AuditSink::disabled(),
    }
}

/// Build runtime state from the environment.
///
/// [`Config`] comes from [`Config::from_env`]. The store is selected by `FAMILIAR_STORE`:
/// - `memory` (default): empty [`InMemoryStore`] — no database required.
/// - `postgres`: connect `FAMILIAR_DATABASE_URL` (or `DATABASE_URL`), run the idempotent migration,
///   wire [`PgStore`].
///
/// The audit sink is enabled by `AUDIT_ENABLED` + `WATCHTOWER_URL` + `AUDIT_INGEST_TOKEN`. Returns
/// an error string on misconfiguration so `main` can fail loudly.
pub async fn build_state_from_env() -> Result<AppState, String> {
    let config = Config::from_env();

    // One store kind selects BOTH domains: `/chat` (conversations/messages) and `/flows`
    // (flows/runs). In `postgres` mode both schemas live in the SAME database (two pools, one URL);
    // each runs its own idempotent migration.
    let store_kind = env_nonempty("FAMILIAR_STORE").unwrap_or_else(|| "memory".to_string());
    let store: Arc<dyn Store>;
    let flows: Arc<dyn crate::flows::store::FlowStore>;
    match store_kind.as_str() {
        "postgres" => {
            let database_url = env_nonempty("FAMILIAR_DATABASE_URL")
                .or_else(|| env_nonempty("DATABASE_URL"))
                .ok_or_else(|| "FAMILIAR_STORE=postgres requires FAMILIAR_DATABASE_URL".to_string())?;
            tracing::info!("FAMILIAR_STORE=postgres — connecting to database");
            let pg = PgStore::connect(&database_url)
                .await
                .map_err(|e| format!("connect postgres: {e}"))?;
            pg.migrate()
                .await
                .map_err(|e| format!("run migration: {e}"))?;
            let pg_flows = crate::flows::store::PgFlowStore::connect(&database_url)
                .await
                .map_err(|e| format!("connect postgres (flows): {e}"))?;
            pg_flows
                .migrate()
                .await
                .map_err(|e| format!("run flows migration: {e}"))?;
            tracing::info!("postgres stores ready (chat + flows migrated, one database)");
            store = Arc::new(pg);
            flows = Arc::new(pg_flows);
        }
        "memory" => {
            store = Arc::new(InMemoryStore::new());
            flows = Arc::new(crate::flows::store::InMemoryFlowStore::new());
        }
        other => return Err(format!("unknown FAMILIAR_STORE={other} (use memory|postgres)")),
    };

    let rate = Arc::new(RateLimiter::new(
        config.rate_capacity,
        config.rate_refill_per_sec,
    ));

    let audit = AuditSink::start(
        env_truthy("AUDIT_ENABLED"),
        &env_nonempty("WATCHTOWER_URL").unwrap_or_default(),
        env_nonempty("AUDIT_INGEST_TOKEN").as_deref(),
    );

    tracing::info!(url = %config.relay_url, model = %config.relay_model, "Relay gateway configured");

    Ok(AppState {
        config: Arc::new(config),
        store,
        flows,
        rate,
        http: build_http_client(),
        audit,
    })
}

/// The shared reqwest client used to call Relay (rustls; bounded timeout so a slow Relay cannot
/// hang a request indefinitely — the handler degrades to an "assistant unavailable" note instead).
fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("failed to build reqwest client")
}

/// Interpret a boolean-ish env var (`on` / `true` / `1` / `yes`, case-insensitive).
fn env_truthy(key: &str) -> bool {
    matches!(
        std::env::var(key)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "on" | "true" | "1" | "yes"
    )
}

/// Current wall-clock time in epoch seconds (`created_at` / `updated_at` granularity).
pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX epoch")
        .as_secs() as i64
}

/// A collision-free id with the given `prefix`: 12 CSPRNG bytes hex-encoded. Used for conversation
/// + message row ids (so two messages minted in the same handler never share an id).
pub fn new_id(prefix: &str) -> String {
    let mut bytes = [0u8; 12];
    getrandom::getrandom(&mut bytes).expect("OS CSPRNG unavailable");
    format!("{prefix}_{}", hex::encode(bytes))
}
