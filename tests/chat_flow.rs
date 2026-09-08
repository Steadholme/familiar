//! End-to-end HTTP flow over the in-memory store (NO database, NO live Relay).
//!
//! Drives the real `app` router via `tower::oneshot`, exactly like the rest of the estate. The
//! Relay endpoint is pointed at a dead local port so `relay::complete` fails fast and the handler
//! exercises its graceful "assistant unavailable" degrade path (NEVER a 500). Covers: health, the
//! SSO/CSRF guards, new-chat, the message round-trip, ownership isolation, the JSON history
//! endpoint, and reply sanitization.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use familiar::audit::AuditSink;
use familiar::config::Config;
use familiar::flows::store::InMemoryFlowStore;
use familiar::ratelimit::RateLimiter;
use familiar::store::InMemoryStore;
use familiar::{app, AppState};
use tower::ServiceExt;

const CSRF: &str = "tok_csrf_for_tests";

/// State whose Relay URL points at a dead local port: every call fails fast (connection refused),
/// so the message handler always takes its graceful degrade path.
fn test_state() -> AppState {
    let mut config = Config::dev();
    config.relay_url = "http://127.0.0.1:1/v1/chat/completions".to_string();
    let rate = Arc::new(RateLimiter::new(
        config.rate_capacity,
        config.rate_refill_per_sec,
    ));
    AppState {
        config: Arc::new(config),
        store: Arc::new(InMemoryStore::new()),
        flows: Arc::new(InMemoryFlowStore::new()),
        rate,
        http: reqwest::Client::new(),
        audit: AuditSink::disabled(),
    }
}

#[tokio::test]
async fn static_assets_are_public_immutable_and_typed() {
    for (path, content_type) in [
        ("/assets/familiar-20260908.css", "text/css; charset=utf-8"),
        (
            "/assets/familiar-chat-20260908.js",
            "text/javascript; charset=utf-8",
        ),
    ] {
        let response = app(test_state())
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            content_type
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            response
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .unwrap(),
            "nosniff"
        );
    }
}

#[tokio::test]
async fn full_chat_flow_in_memory() {
    let state = test_state();

    // --- health ------------------------------------------------------------
    let (status, _) = call(&state, get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);

    // --- GET / without identity -> 401 -------------------------------------
    let (status, _) = call(&state, get("/")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no X-Auth -> 401");

    // --- GET / with identity: empty state ----------------------------------
    let (status, body) = call(
        &state,
        get_auth_with_language("/", "u_alice", "alice@hf", "zh-CN, en;q=0.5"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Start a new chat"), "empty-state CTA");
    assert!(body.contains(r#"href="/assets/familiar-20260908.css""#));
    assert!(body.contains(r#"src="/assets/familiar-chat-20260908.js""#));
    assert!(!body.contains("<style>"));
    assert!(body.contains(r#"<html lang="zh-Hans">"#));
    assert!(body.contains(r#"href="/_gw/lang?to=zh" aria-current="true""#));

    // --- POST new chat without CSRF -> 401 ---------------------------------
    let body = form(&[("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf("/api/conversations", &body, Some(("u_alice", "alice@hf"))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "CSRF mismatch -> 401");

    // --- create a conversation ---------------------------------------------
    let body = form(&[("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            "/api/conversations",
            &body,
            Some(("u_alice", "alice@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    let location = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    assert!(location.starts_with("/?c=conv_"), "redirect to new chat");
    let conv_id = location.trim_start_matches("/?c=").to_string();

    // --- send a message: stored, Relay down -> graceful note ---------------
    let msg = "Tell me about the estate. <script>alert(1)</script>";
    let body = form(&[("content", msg), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_alice", "alice@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // --- the thread now renders the user turn + the unavailable note -------
    let (status, body) = call(&state, get_auth(&location, "u_alice", "alice@hf")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("Tell me about the estate."),
        "user turn shown"
    );
    assert!(
        body.contains("temporarily unavailable"),
        "graceful note persisted + rendered when Relay is down"
    );
    assert!(!body.contains("<script>alert(1)"), "user content escaped");
    assert!(body.contains("&lt;script&gt;"), "shown as escaped text");
    // Auto-titled from the first user turn (no longer the default).
    assert!(body.contains("Tell me about the estate"));

    // --- JSON history -------------------------------------------------------
    let (status, body) = call(
        &state,
        get_auth(
            &format!("/api/conversations/{conv_id}"),
            "u_alice",
            "alice@hf",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["id"], conv_id);
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "user + assistant persisted");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[1]["role"], "assistant");

    // --- ownership isolation: another user can't see or post --------------
    let (status, _) = call(
        &state,
        get_auth(
            &format!("/api/conversations/{conv_id}"),
            "u_mallory",
            "m@hf",
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "non-owner sees 404 (no leak)"
    );

    let body = form(&[("content", "hijack"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_mallory", "m@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot post");
}

#[tokio::test]
async fn regenerate_rename_and_delete_flow() {
    let state = test_state();

    // Open a chat + send one message (Relay down -> graceful note persisted as the assistant turn).
    let conv_id = open_chat(&state, "u_dana", "dana@hf").await;
    let body = form(&[("content", "first question"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_dana", "dana@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // Two messages so far: user + assistant.
    assert_eq!(message_count(&state, &conv_id, "u_dana").await, 2);

    // --- regenerate: drops the trailing assistant turn, re-asks, ends at 2 again -----------
    let body = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/regenerate"),
            &body,
            Some(("u_dana", "dana@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "regenerate redirects");
    let msgs = messages(&state, &conv_id, "u_dana").await;
    assert_eq!(msgs.len(), 2, "still user + one (fresh) assistant turn");
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[0]["content"], "first question", "user turn preserved");
    assert_eq!(msgs[1]["role"], "assistant");

    // Non-owner cannot regenerate.
    let body = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/regenerate"),
            &body,
            Some(("u_evil", "evil@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot regenerate");

    // --- rename: title changes, message set is untouched ------------------------------------
    let body = form(&[("title", "Renamed thread"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/rename"),
            &body,
            Some(("u_dana", "dana@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "rename redirects");
    let (status, body) = call(
        &state,
        get_auth(
            &format!("/api/conversations/{conv_id}"),
            "u_dana",
            "dana@hf",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["title"], "Renamed thread");

    // Blank rename is rejected.
    let body = form(&[("title", "   "), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/rename"),
            &body,
            Some(("u_dana", "dana@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "empty title rejected");

    // Rename without CSRF is rejected.
    let body = form(&[("title", "hijacked"), ("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/rename"),
            &body,
            Some(("u_dana", "dana@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "rename needs CSRF");

    // --- delete: non-owner blocked, then owner deletes it -----------------------------------
    let body = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/delete"),
            &body,
            Some(("u_evil", "evil@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot delete");

    let body = form(&[("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/delete"),
            &body,
            Some(("u_dana", "dana@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        resp.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/"),
        "delete bounces to the index"
    );

    // Gone: the owner now gets a 404 (conversation + its messages removed).
    let (status, _) = call(
        &state,
        get_auth(
            &format!("/api/conversations/{conv_id}"),
            "u_dana",
            "dana@hf",
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "conversation deleted");
}

#[tokio::test]
async fn edit_user_message_truncates_and_reruns() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_edit", "edit@hf").await;

    send_message(&state, &conv_id, "u_edit", "edit@hf", "first question").await;
    send_message(&state, &conv_id, "u_edit", "edit@hf", "second question").await;

    let before = messages(&state, &conv_id, "u_edit").await;
    assert_eq!(before.len(), 4, "two user turns + two assistant turns");
    let user_a_id = before[0]["id"].as_str().unwrap().to_string();
    let asst_a_id = before[1]["id"].as_str().unwrap().to_string();
    let user_b_id = before[2]["id"].as_str().unwrap().to_string();
    let asst_b_id = before[3]["id"].as_str().unwrap().to_string();

    let body = form(&[("content", "edited first"), ("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/messages/{user_a_id}/edit"),
            &body,
            Some(("u_edit", "edit@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER, "edit redirects");
    assert_eq!(
        resp.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some(format!("/?c={conv_id}").as_str()),
        "edit bounces back to the conversation"
    );

    let after = messages(&state, &conv_id, "u_edit").await;
    assert_eq!(after.len(), 2, "edited user turn + fresh assistant reply");
    assert_eq!(after[0]["role"], "user");
    assert_eq!(after[0]["content"], "edited first");
    assert_eq!(after[1]["role"], "assistant");

    let remaining_ids = after
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(
        !remaining_ids.contains(&asst_a_id.as_str())
            && !remaining_ids.contains(&user_b_id.as_str())
            && !remaining_ids.contains(&asst_b_id.as_str()),
        "old assistant + lower tail were removed"
    );

    let (status, page) = call(
        &state,
        get_auth(&format!("/?c={conv_id}"), "u_edit", "edit@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("edited first"), "edited content renders");
    assert!(
        !page.contains("second question"),
        "truncated tail no longer renders"
    );
    assert!(
        page.contains("Save &amp; submit"),
        "user bubbles expose the edit form"
    );
    assert!(
        page.contains("data-message-id="),
        "message id is available on the bubble"
    );
}

#[tokio::test]
async fn edit_requires_csrf() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_csrf", "csrf@hf").await;
    send_message(&state, &conv_id, "u_csrf", "csrf@hf", "original").await;
    let user_id = messages(&state, &conv_id, "u_csrf").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let body = form(&[("content", "edited")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages/{user_id}/edit"),
            &body,
            Some(("u_csrf", "csrf@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "edit needs CSRF token");

    let body = form(&[("content", "edited"), ("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages/{user_id}/edit"),
            &body,
            Some(("u_csrf", "csrf@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "wrong CSRF rejected");
}

#[tokio::test]
async fn edit_is_owner_scoped() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_alice_edit", "alice@hf").await;
    send_message(
        &state,
        &conv_id,
        "u_alice_edit",
        "alice@hf",
        "alice question",
    )
    .await;
    let user_id = messages(&state, &conv_id, "u_alice_edit").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let body = form(&[("content", "bob edit"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages/{user_id}/edit"),
            &body,
            Some(("u_bob", "bob@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner sees 404");
}

#[tokio::test]
async fn edit_nonexistent_mid() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_missing", "missing@hf").await;

    let body = form(&[("content", "edited"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages/msg_missing/edit"),
            &body,
            Some(("u_missing", "missing@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "unknown message is 404");
}

#[tokio::test]
async fn edit_assistant_message_rejected() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_role", "role@hf").await;
    send_message(&state, &conv_id, "u_role", "role@hf", "cannot edit reply").await;
    let assistant_id = messages(&state, &conv_id, "u_role").await[1]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let body = form(&[("content", "rewritten model words"), ("csrf_token", CSRF)]);
    let (status, body) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages/{assistant_id}/edit"),
            &body,
            Some(("u_role", "role@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "assistant turn rejected");
    assert!(
        body.contains("only your own messages can be edited"),
        "role guard error is surfaced"
    );
}

#[tokio::test]
async fn edit_blank_content() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_blank", "blank@hf").await;
    send_message(&state, &conv_id, "u_blank", "blank@hf", "original").await;
    let user_id = messages(&state, &conv_id, "u_blank").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();

    let body = form(&[("content", "   "), ("csrf_token", CSRF)]);
    let (status, body) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages/{user_id}/edit"),
            &body,
            Some(("u_blank", "blank@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "blank edit rejected");
    assert!(
        body.contains("message is required"),
        "blank-content error is surfaced"
    );
}

#[tokio::test]
async fn regenerate_requires_trailing_assistant_turn() {
    let state = test_state();
    // A brand-new chat has no assistant reply yet -> nothing to regenerate -> 400.
    let conv_id = open_chat(&state, "u_ida", "ida@hf").await;
    let body = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/regenerate"),
            &body,
            Some(("u_ida", "ida@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "nothing to regenerate");
}

#[tokio::test]
async fn empty_message_is_rejected() {
    let state = test_state();

    // Open a chat.
    let body = form(&[("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            "/api/conversations",
            &body,
            Some(("u_bob", "bob@hf")),
        ))
        .await
        .unwrap();
    let location = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .to_string();
    let conv_id = location.trim_start_matches("/?c=").to_string();

    // Blank content -> 400.
    let body = form(&[("content", "   "), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_bob", "bob@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn per_user_rate_cap_trips() {
    // A tiny bucket: capacity 2, no refill. Build state with that cap.
    let mut config = Config::dev();
    config.relay_url = "http://127.0.0.1:1/v1/chat/completions".to_string();
    config.rate_capacity = 2.0;
    config.rate_refill_per_sec = 0.0;
    let rate = Arc::new(RateLimiter::new(
        config.rate_capacity,
        config.rate_refill_per_sec,
    ));
    let state = AppState {
        config: Arc::new(config),
        store: Arc::new(InMemoryStore::new()),
        flows: Arc::new(InMemoryFlowStore::new()),
        rate,
        http: reqwest::Client::new(),
        audit: AuditSink::disabled(),
    };

    // Open a chat.
    let body = form(&[("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            "/api/conversations",
            &body,
            Some(("u_c", "c@hf")),
        ))
        .await
        .unwrap();
    let conv_id = resp
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .trim_start_matches("/?c=")
        .to_string();

    let send = || {
        let body = form(&[("content", "hi"), ("csrf_token", CSRF)]);
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_c", "c@hf")),
        )
    };

    let (s1, _) = call(&state, send()).await;
    let (s2, _) = call(&state, send()).await;
    let (s3, _) = call(&state, send()).await;
    assert_eq!(s1, StatusCode::SEE_OTHER);
    assert_eq!(s2, StatusCode::SEE_OTHER);
    assert_eq!(s3, StatusCode::TOO_MANY_REQUESTS, "third ask trips the cap");
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Open a new conversation as `(sub, email)` and return its id.
async fn open_chat(state: &AppState, sub: &str, email: &str) -> String {
    let body = form(&[("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf("/api/conversations", &body, Some((sub, email))))
        .await
        .unwrap();
    resp.headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap()
        .trim_start_matches("/?c=")
        .to_string()
}

async fn send_message(state: &AppState, conv_id: &str, sub: &str, email: &str, content: &str) {
    let body = form(&[("content", content), ("csrf_token", CSRF)]);
    let (status, _) = call(
        state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some((sub, email)),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "message send redirects");
}

/// Fetch a conversation's messages (as owner) via the JSON history endpoint.
async fn messages(state: &AppState, conv_id: &str, sub: &str) -> Vec<serde_json::Value> {
    let (status, body) = call(
        state,
        get_auth(&format!("/api/conversations/{conv_id}"), sub, "x@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    v["messages"].as_array().cloned().unwrap_or_default()
}

async fn message_count(state: &AppState, conv_id: &str, sub: &str) -> usize {
    messages(state, conv_id, sub).await.len()
}

async fn call(state: &AppState, req: Request<Body>) -> (StatusCode, String) {
    let resp = app(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn get(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

fn get_auth(uri: &str, sub: &str, email: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("x-auth-subject", sub)
        .header("x-auth-email", email)
        .body(Body::empty())
        .unwrap()
}

fn get_auth_with_language(
    uri: &str,
    sub: &str,
    email: &str,
    accept_language: &str,
) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("x-auth-subject", sub)
        .header("x-auth-email", email)
        .header(header::ACCEPT_LANGUAGE, accept_language)
        .body(Body::empty())
        .unwrap()
}

/// Build a urlencoded POST carrying the test CSRF cookie + (optionally) gateway identity.
fn post_csrf(uri: &str, body: &str, ident: Option<(&str, &str)>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("__Host-csrf={CSRF}"));
    if let Some((sub, email)) = ident {
        b = b
            .header("x-auth-subject", sub)
            .header("x-auth-email", email);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", k, enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Minimal application/x-www-form-urlencoded value encoder.
fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                o.push(b as char)
            }
            b' ' => o.push('+'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}
