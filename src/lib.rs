//! Familiar — personal AI assistant over the sovereign LLM gateway for the Steadholme stack.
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
//! - `GET  /prompts`                            saved prompt template library (SSO)
//! - `POST /api/prompts`                        create saved prompt (CSRF)
//! - `POST /api/prompts/{id}`                   update saved prompt (CSRF, owner)
//! - `POST /api/prompts/{id}/delete`            delete saved prompt (CSRF, owner)
//! - `POST /api/conversations`                  new chat (CSRF) -> 303 to `/?c={id}`
//! - `POST /api/conversations/{id}/messages`    send a message (CSRF): store, call Relay, store reply
//! - `POST /api/conversations/{id}/stream`      send a message (CSRF): store + call Relay, stream the reply (SSE)
//! - `POST /api/conversations/{id}/regenerate`  drop the last assistant turn + re-ask Relay (CSRF)
//! - `POST /api/conversations/{id}/messages/{mid}/edit` edit a user turn, truncate tail, re-ask Relay (CSRF)
//! - `POST /api/conversations/{id}/rename`       rename a conversation (CSRF)
//! - `POST /api/conversations/{id}/pin`          pin/unpin a conversation (CSRF, owner)
//! - `POST /api/conversations/{id}/pin.json`      pin/unpin (JSON twin; optimistic UI)
//! - `POST /api/conversations/{id}/rename.json`   rename (JSON twin; optimistic UI)
//! - `POST /api/conversations/{id}/delete.json`   delete (JSON twin; optimistic UI)
//! - `POST /api/conversations/{id}/customize`    set the per-conversation persona (CSRF, owner)
//! - `POST /api/conversations/{id}/knowledge`    set conversation reference text (CSRF, owner)
//! - `POST /api/conversations/{id}/share`        create a public read-only share link (CSRF, owner)
//! - `POST /api/conversations/{id}/shares/{token}/revoke` revoke a share link (CSRF, owner)
//! - `GET  /share/{token}`                       public read-only shared transcript (no SSO)
//! - `GET  /api/conversations/{id}/export`       Markdown transcript download (owner)
//! - `POST /api/conversations/{id}/delete`       delete a conversation + its messages (CSRF, owner)
//! - `GET  /api/conversations/{id}`             JSON history of one conversation
//! - `POST /api/conversations/{id}/actions/{aid}/confirm`  record + open a proposed action's deep link (CSRF)
//! - `POST /api/conversations/{id}/actions/{aid}/dismiss`  discard a proposed action (CSRF)

pub mod actions;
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

tokio::task_local! {
    /// Request-scoped locale bridge for `IntoResponse` error shells, which receive no headers.
    static REQUEST_LOCALE: odyssey::Locale;
}

/// The current request locale for branded error rendering; defaults to English outside HTTP scope.
pub(crate) fn request_locale() -> odyssey::Locale {
    REQUEST_LOCALE
        .try_with(|locale| *locale)
        .unwrap_or(odyssey::Locale::En)
}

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
        .route(handlers::APP_CSS_PATH, get(handlers::app_css_asset))
        .route(handlers::CHAT_JS_PATH, get(handlers::chat_js_asset))
        // --- /chat route group: conversations + messages ---------------------
        .route("/", get(handlers::chat::index))
        .route("/prompts", get(handlers::chat::prompts_page))
        .route("/share/{token}", get(handlers::chat::public_share))
        .route("/api/prompts", post(handlers::chat::create_prompt))
        .route("/api/prompts/{id}", post(handlers::chat::update_prompt))
        .route(
            "/api/prompts/{id}/delete",
            post(handlers::chat::delete_prompt),
        )
        .route(
            "/api/conversations",
            post(handlers::chat::create_conversation),
        )
        .route(
            "/api/conversations/{id}",
            get(handlers::chat::conversation_json),
        )
        .route(
            "/api/conversations/{id}/messages",
            post(handlers::chat::post_message),
        )
        // Progressive-enhancement twin of `messages`: same guards + persistence, but streams the
        // assistant reply back as `text/event-stream` (the UI JS consumes it; non-JS uses `messages`).
        .route(
            "/api/conversations/{id}/stream",
            post(handlers::chat::stream_message),
        )
        .route(
            "/api/conversations/{id}/regenerate",
            post(handlers::chat::regenerate_message),
        )
        .route(
            "/api/conversations/{id}/messages/{mid}/edit",
            post(handlers::chat::edit_message),
        )
        .route(
            "/api/conversations/{id}/messages/{mid}/edit/stream",
            post(handlers::chat::edit_message_stream),
        )
        .route(
            "/api/conversations/{id}/rename",
            post(handlers::chat::rename_conversation),
        )
        .route(
            "/api/conversations/{id}/pin",
            post(handlers::chat::pin_conversation),
        )
        // JSON twins (progressive enhancement): same guards + audit + store method as the form
        // routes above, but answer a small JSON envelope so the UI can update optimistically without
        // a full-page reload. The form routes stay for no-JS clients.
        .route(
            "/api/conversations/{id}/pin.json",
            post(handlers::chat::pin_conversation_json),
        )
        .route(
            "/api/conversations/{id}/rename.json",
            post(handlers::chat::rename_conversation_json),
        )
        .route(
            "/api/conversations/{id}/delete.json",
            post(handlers::chat::delete_conversation_json),
        )
        .route(
            "/api/conversations/{id}/customize",
            post(handlers::chat::customize_conversation),
        )
        .route(
            "/api/conversations/{id}/knowledge",
            post(handlers::chat::update_conversation_knowledge),
        )
        .route(
            "/api/conversations/{id}/share",
            post(handlers::chat::create_conversation_share),
        )
        .route(
            "/api/conversations/{id}/shares/{token}/revoke",
            post(handlers::chat::revoke_conversation_share),
        )
        .route(
            "/api/conversations/{id}/export",
            get(handlers::chat::export_conversation),
        )
        .route(
            "/api/conversations/{id}/delete",
            post(handlers::chat::delete_conversation),
        )
        // Confirm-before-commit: record the user's decision on a proposed action, then bounce to
        // the sibling compose deep link (confirm) or back to the thread (dismiss). Both are local
        // CSRF-guarded writes; NEITHER POSTs to a sibling.
        .route(
            "/api/conversations/{id}/actions/{action_id}/confirm",
            post(handlers::chat::confirm_action),
        )
        .route(
            "/api/conversations/{id}/actions/{action_id}/dismiss",
            post(handlers::chat::dismiss_action),
        )
        // --- /flows route group: flows + runs (the cascade step-DSL engine) --
        .route("/flows", get(flows::handlers::console::index))
        .route("/api/flows", post(flows::handlers::console::create_flow))
        .route(
            "/api/flows/{id}/run",
            post(flows::handlers::console::run_flow),
        )
        .route("/flows/run/{id}", get(flows::handlers::runs::view))
        // Reject a forged gateway identity (spoofed X-Auth-* from a rogue in-network peer):
        // when GATEWAY_HMAC_KEY is set, an injected identity MUST carry a valid X-Auth-Sig.
        // No-op when the key is unset or no identity is present (healthz / dev).
        .layer(axum::middleware::from_fn(require_gateway_sig))
        .with_state(state)
}

/// Enforce [`auth::gateway_identity_ok`] and scope the resolved locale for downstream error shells.
async fn require_gateway_sig(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let locale = handlers::locale_of(req.headers());
    REQUEST_LOCALE
        .scope(locale, async move {
            use axum::response::IntoResponse;
            if auth::gateway_identity_ok(req.headers()) {
                next.run(req).await
            } else {
                (
                    axum::http::StatusCode::UNAUTHORIZED,
                    "invalid or missing gateway identity signature",
                )
                    .into_response()
            }
        })
        .await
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

    // Durability guard: in prod (or when REQUIRE_PERSISTENCE is truthy) the volatile in-memory
    // store silently drops every conversation/message/flow (both surfaces) on restart. Refuse to
    // boot on it here — startup only, never mid-request. With STEADHOLME_PROFILE unset dev stays
    // memory-friendly.
    let require_persistence = env_prod_profile() || env_truthy("REQUIRE_PERSISTENCE");

    let store: Arc<dyn Store>;
    let flows: Arc<dyn crate::flows::store::FlowStore>;
    match store_kind.as_str() {
        "postgres" => {
            let database_url = env_nonempty("FAMILIAR_DATABASE_URL")
                .or_else(|| env_nonempty("DATABASE_URL"))
                .ok_or_else(|| {
                    "FAMILIAR_STORE=postgres requires FAMILIAR_DATABASE_URL".to_string()
                })?;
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
            if require_persistence {
                return Err(
                    "STEADHOLME_PROFILE=prod (or REQUIRE_PERSISTENCE) forbids the volatile in-memory \
                     store: set FAMILIAR_STORE=postgres and FAMILIAR_DATABASE_URL (or DATABASE_URL)"
                        .to_string(),
                );
            }
            store = Arc::new(InMemoryStore::new());
            flows = Arc::new(crate::flows::store::InMemoryFlowStore::new());
        }
        other => {
            return Err(format!(
                "unknown FAMILIAR_STORE={other} (use memory|postgres)"
            ))
        }
    };

    tracing::info!(store = %store_kind, "durability posture");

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

/// True when `STEADHOLME_PROFILE` names the production posture (`prod`, case-insensitive). Mirrors
/// [`env_truthy`]: absent/other values leave dev in its memory-friendly default.
fn env_prod_profile() -> bool {
    std::env::var("STEADHOLME_PROFILE")
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("prod")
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

/// Current wall-clock time in epoch nanoseconds (fits a `u64` for ~290 years). Backs the
/// monotonic id prefix below.
fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before UNIX epoch")
        .as_nanos() as u64
}

/// A collision-free, STRICTLY-MONOTONIC id with the given `prefix`: a fixed-width (zero-padded)
/// creation-time component followed by 6 CSPRNG bytes. The time component is forced strictly
/// increasing per process (an atomic high-water mark bumps it by 1 when the clock hasn't advanced),
/// so `ORDER BY id` reflects insertion order even when two rows are minted within the same clock
/// tick OR share the same second-granularity `created_at` — e.g. a user message and its assistant
/// reply persisted back-to-back in one handler. The random suffix keeps ids unguessable + unique
/// across a (rare) backwards clock step.
pub fn new_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let wall = now_nanos();
    let seq = LAST
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |last| {
            Some(if wall > last { wall } else { last + 1 })
        })
        .unwrap_or(wall);
    let mut bytes = [0u8; 6];
    getrandom::getrandom(&mut bytes).expect("OS CSPRNG unavailable");
    // No separator between the fixed-width seq and the random suffix: everything after the
    // `{prefix}_` stays purely alphanumeric (matching the prior id shape), while the zero-padded
    // seq still makes ids sort by creation order.
    format!("{prefix}_{seq:020}{}", hex::encode(bytes))
}
