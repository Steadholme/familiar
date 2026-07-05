//! End-to-end flow for the progressive-enhancement JSON twin endpoints (pin / rename / delete)
//! over the in-memory store (NO database, NO live Relay).
//!
//! These mirror the existing form routes exactly — same SSO + double-submit CSRF + owner-scope 404
//! + audit — but answer a small JSON envelope so the chat UI can update optimistically without a
//! full-page reload. This suite asserts the payloads, the persisted effects, and that every guard
//! still applies. The original form routes are covered by `tests/chat_flow.rs` /
//! `tests/manage_flow.rs` and remain unchanged.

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
async fn pin_json_toggles_and_reports_state() {
    let state = test_state();
    let conv = open_chat(&state, "u_pin", "pin@hf").await;

    // Pin -> {"ok":true,"pinned":true}; the flag is persisted (reflected in the JSON history view).
    let (status, body) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/pin.json"),
            &form(&[("csrf_token", CSRF)]),
            Some(("u_pin", "pin@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pin.json returns 200");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["pinned"], true);
    assert_eq!(conv_json(&state, &conv, "u_pin").await["pinned"], true);

    // Toggle again -> unpinned.
    let (_, body) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/pin.json"),
            &form(&[("csrf_token", CSRF)]),
            Some(("u_pin", "pin@hf")),
        ),
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["pinned"], false);
    assert_eq!(conv_json(&state, &conv, "u_pin").await["pinned"], false);

    // Guards: CSRF mismatch -> 401, non-owner -> 404 (no existence leak).
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/pin.json"),
            &form(&[("csrf_token", "WRONG")]),
            Some(("u_pin", "pin@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "pin.json needs CSRF");

    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/pin.json"),
            &form(&[("csrf_token", CSRF)]),
            Some(("u_evil", "e@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot pin");
}

#[tokio::test]
async fn rename_json_updates_and_returns_normalized_title() {
    let state = test_state();
    let conv = open_chat(&state, "u_ren", "ren@hf").await;

    // Whitespace is collapsed server-side; the normalized title is echoed back.
    let (status, body) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/rename.json"),
            &form(&[("title", "  Incident   review  "), ("csrf_token", CSRF)]),
            Some(("u_ren", "ren@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], true);
    assert_eq!(v["title"], "Incident review");
    assert_eq!(
        conv_json(&state, &conv, "u_ren").await["title"],
        "Incident review"
    );

    // Blank title -> 400 (nothing persisted).
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/rename.json"),
            &form(&[("title", "   "), ("csrf_token", CSRF)]),
            Some(("u_ren", "ren@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "blank title rejected");
    assert_eq!(
        conv_json(&state, &conv, "u_ren").await["title"],
        "Incident review"
    );

    // Guards.
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/rename.json"),
            &form(&[("title", "hijack"), ("csrf_token", "WRONG")]),
            Some(("u_ren", "ren@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "rename.json needs CSRF");

    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/rename.json"),
            &form(&[("title", "hijack"), ("csrf_token", CSRF)]),
            Some(("u_evil", "e@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot rename");
}

#[tokio::test]
async fn delete_json_removes_conversation_and_guards() {
    let state = test_state();
    let conv = open_chat(&state, "u_del", "del@hf").await;

    // Non-owner blocked (404) before the real delete.
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/delete.json"),
            &form(&[("csrf_token", CSRF)]),
            Some(("u_evil", "e@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot delete");

    // CSRF mismatch blocked.
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/delete.json"),
            &form(&[("csrf_token", "WRONG")]),
            Some(("u_del", "del@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "delete.json needs CSRF");

    // Owner delete -> {"ok":true}; the conversation is gone.
    let (status, body) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/delete.json"),
            &form(&[("csrf_token", CSRF)]),
            Some(("u_del", "del@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["ok"], true);

    let (status, _) = call(
        &state,
        get_auth(&format!("/api/conversations/{conv}"), "u_del", "del@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "conversation deleted");
}

// ---------------------------------------------------------------------------
// helpers (mirroring tests/chat_flow.rs)
// ---------------------------------------------------------------------------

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

async fn conv_json(state: &AppState, conv_id: &str, sub: &str) -> serde_json::Value {
    let (status, body) = call(
        state,
        get_auth(&format!("/api/conversations/{conv_id}"), sub, "x@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_str(&body).unwrap()
}

async fn call(state: &AppState, req: Request<Body>) -> (StatusCode, String) {
    let resp = app(state.clone()).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

fn get_auth(uri: &str, sub: &str, email: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("x-auth-subject", sub)
        .header("x-auth-email", email)
        .body(Body::empty())
        .unwrap()
}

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
