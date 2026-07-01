//! End-to-end HTTP flow for the SSE streaming send path over the in-memory store (NO database, NO
//! live Relay).
//!
//! Drives the real `app` router via `tower::oneshot`. The Relay endpoint is pointed at a dead local
//! port so `relay::complete` fails fast and the handler exercises its graceful "assistant
//! unavailable" degrade path (NEVER a 500) — the degraded note is what gets streamed. Covers: the
//! SSE content-type + token/`done` framing, that BOTH turns are persisted exactly like the one-shot
//! path (history is never lost), and the same SSO/CSRF/owner/validation guards as `/messages`.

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
async fn stream_send_persists_and_frames_sse() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_sam", "sam@hf").await;

    // --- POST to the stream endpoint: 200 + text/event-stream, degraded note streamed -----------
    let body = form(&[
        ("content", "Explain the estate. <script>alert(1)</script>"),
        ("csrf_token", CSRF),
    ]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_sam", "sam@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "stream endpoint returns 200");
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(ctype, "text/event-stream", "SSE content-type");

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let sse = String::from_utf8_lossy(&bytes).to_string();
    // Token events carry the (chunked) degraded note; the terminal event tells the client to reload.
    assert!(
        sse.contains("data: {\"t\":"),
        "at least one token event framed"
    );
    assert!(
        sse.contains("temporarily"),
        "the degraded note is streamed when Relay is down"
    );
    assert!(sse.contains("\"done\":true"), "terminal done event present");
    assert!(sse.contains(&conv_id), "done event carries the conversation id");
    // The reassembled token text is inert on the wire (escaped inside JSON); no live <script> tag.
    assert!(!sse.contains("<script>alert(1)</script>"), "no raw markup on the wire");

    // --- history: user + assistant persisted EXACTLY like the one-shot path ---------------------
    let (status, hbody) = call(
        &state,
        get_auth(&format!("/api/conversations/{conv_id}"), "u_sam", "sam@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&hbody).unwrap();
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "user + assistant persisted by the stream path");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "Explain the estate. <script>alert(1)</script>");
    assert_eq!(messages[1]["role"], "assistant");
    assert!(
        messages[1]["content"].as_str().unwrap().contains("temporarily unavailable"),
        "the degraded note is the persisted assistant turn"
    );
}

#[tokio::test]
async fn stream_send_enforces_guards() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_gwen", "gwen@hf").await;

    // CSRF mismatch -> 401 (nothing streamed / committed).
    let body = form(&[("content", "hi"), ("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_gwen", "gwen@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "stream needs CSRF");

    // Non-owner -> 404 (no existence leak).
    let body = form(&[("content", "hijack"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_evil", "evil@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot stream");

    // Empty content -> 400 (identical to the one-shot path).
    let body = form(&[("content", "   "), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_gwen", "gwen@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "empty message rejected");

    // No identity -> 401.
    let body = form(&[("content", "hi"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(&format!("/api/conversations/{conv_id}/stream"), &body, None),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "no SSO identity -> 401");

    // History untouched by the rejected attempts (chat still empty).
    let (_, hbody) = call(
        &state,
        get_auth(&format!("/api/conversations/{conv_id}"), "u_gwen", "gwen@hf"),
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&hbody).unwrap();
    assert_eq!(v["messages"].as_array().unwrap().len(), 0, "no writes on guard failure");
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
        b = b.header("x-auth-subject", sub).header("x-auth-email", email);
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
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => o.push(b as char),
            b' ' => o.push('+'),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}
