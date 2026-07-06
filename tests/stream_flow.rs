//! End-to-end HTTP flow for the SSE streaming send path over the in-memory store (NO database, NO
//! live Relay).
//!
//! Drives the real `app` router via `tower::oneshot`. The Relay endpoint is pointed at a dead local
//! port so `relay::complete` fails fast and the handler exercises its graceful "assistant
//! unavailable" degrade path (NEVER a 500) — the degraded note is what gets streamed. Covers: the
//! SSE content-type + token/`done` framing, that BOTH turns are persisted exactly like the one-shot
//! path (history is never lost), and the same SSO/CSRF/owner/validation guards as `/messages`.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use familiar::audit::AuditSink;
use familiar::config::Config;
use familiar::flows::store::InMemoryFlowStore;
use familiar::ratelimit::RateLimiter;
use familiar::store::InMemoryStore;
use familiar::{app, AppState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tower::ServiceExt;

const CSRF: &str = "tok_csrf_for_tests";

/// State whose Relay URL points at a dead local port: `open_stream` (and the one-shot fallback)
/// fail fast, so the stream handler always takes its graceful degrade path.
fn test_state() -> AppState {
    state_with_relay("http://127.0.0.1:1/v1/chat/completions")
}

/// State whose Relay URL points at `relay_url` (a live mock in the native-stream tests).
fn state_with_relay(relay_url: &str) -> AppState {
    let mut config = Config::dev();
    config.relay_url = relay_url.to_string();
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
    assert!(
        sse.contains(&conv_id),
        "done event carries the conversation id"
    );
    // The reassembled token text is inert on the wire (escaped inside JSON); no live <script> tag.
    assert!(
        !sse.contains("<script>alert(1)</script>"),
        "no raw markup on the wire"
    );

    // --- history: user + assistant persisted EXACTLY like the one-shot path ---------------------
    let (status, hbody) = call(
        &state,
        get_auth(&format!("/api/conversations/{conv_id}"), "u_sam", "sam@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&hbody).unwrap();
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        2,
        "user + assistant persisted by the stream path"
    );
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(
        messages[0]["content"],
        "Explain the estate. <script>alert(1)</script>"
    );
    assert_eq!(messages[1]["role"], "assistant");
    assert!(
        messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("temporarily unavailable"),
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
        get_auth(
            &format!("/api/conversations/{conv_id}"),
            "u_gwen",
            "gwen@hf",
        ),
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&hbody).unwrap();
    assert_eq!(
        v["messages"].as_array().unwrap().len(),
        0,
        "no writes on guard failure"
    );
}

// A complete OpenAI-style SSE stream (role chunk, two content deltas, finish chunk, usage, [DONE])
// — exactly what Relay's native pass-through emits. Concatenating the two `delta.content` fragments
// reproduces "Hello operator.".
const RELAY_SSE: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"operator.\"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n\
data: [DONE]\n\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_stream_forwards_deltas_and_persists() {
    // A live mock Relay that answers `stream:true` with a native OpenAI SSE token stream.
    let relay_url = spawn_relay_sse(RELAY_SSE).await;
    let state = state_with_relay(&relay_url);
    let conv_id = open_chat(&state, "u_nat", "nat@hf").await;

    let body = form(&[("content", "Who runs the estate?"), ("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_nat", "nat@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "native stream returns 200");
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "text/event-stream"
    );

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let sse = String::from_utf8_lossy(&bytes).to_string();

    // Each Relay `delta.content` is forwarded to the browser as a `data: {"t":"…"}` token event —
    // the SAME contract chat.js consumed before, now fed by the NATIVE stream.
    assert!(
        sse.contains("\"t\":\"Hello \""),
        "first delta token forwarded"
    );
    assert!(
        sse.contains("\"t\":\"operator.\""),
        "second delta token forwarded"
    );
    // The role/finish/usage/[DONE] frames carry no content, so they never reach the browser as tokens.
    assert!(
        !sse.contains("relay-stub"),
        "no non-content frame leaks as a token"
    );
    assert!(sse.contains("\"done\":true"), "terminal done event present");
    assert!(
        sse.contains(&conv_id),
        "done event carries the conversation id"
    );

    // The assembled reply is persisted as the assistant turn EXACTLY like the one-shot path.
    let (status, hbody) = call(
        &state,
        get_auth(&format!("/api/conversations/{conv_id}"), "u_nat", "nat@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_str(&hbody).unwrap();
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(
        messages.len(),
        2,
        "user + assembled assistant turn persisted"
    );
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "Who runs the estate?");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(
        messages[1]["content"], "Hello operator.",
        "concatenated deltas are the persisted reply"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_stream_truncates_and_persists_fresh_reply() {
    let relay_url = spawn_relay_sse(RELAY_SSE).await;
    let state = state_with_relay(&relay_url);
    let conv_id = open_chat(&state, "u_edit_stream", "edit-stream@hf").await;

    let body = form(&[("content", "first streamed question"), ("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_edit_stream", "edit-stream@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();

    let body = form(&[
        ("content", "second streamed question"),
        ("csrf_token", CSRF),
    ]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_edit_stream", "edit-stream@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();

    let before = messages(&state, &conv_id, "u_edit_stream").await;
    assert_eq!(before.len(), 4, "seed thread has two user/assistant pairs");
    let first_user_id = before[0]["id"].as_str().unwrap().to_string();
    let second_user_id = before[2]["id"].as_str().unwrap().to_string();

    let body = form(&[
        ("content", "edited streamed question"),
        ("csrf_token", CSRF),
    ]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/messages/{first_user_id}/edit/stream"),
            &body,
            Some(("u_edit_stream", "edit-stream@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "edit stream returns SSE");
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
        "text/event-stream"
    );

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let sse = String::from_utf8_lossy(&bytes).to_string();
    assert!(
        sse.contains("\"t\":\"Hello \"") && sse.contains("\"t\":\"operator.\""),
        "fresh native reply is streamed"
    );
    assert!(sse.contains("\"done\":true"), "terminal done event present");

    let after = messages(&state, &conv_id, "u_edit_stream").await;
    assert_eq!(after.len(), 2, "edit stream truncates lower tail");
    assert_eq!(after[0]["role"], "user");
    assert_eq!(after[0]["content"], "edited streamed question");
    assert_eq!(after[1]["role"], "assistant");
    assert_eq!(after[1]["content"], "Hello operator.");
    assert!(
        after.iter().all(|m| m["id"] != second_user_id),
        "the second user turn was removed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_stream_midstream_error_persists_partial() {
    // A mock Relay that streams two deltas then drops the connection before its declared
    // Content-Length — the client surfaces a mid-stream transport error.
    let relay_url = spawn_relay_truncated().await;
    let state = state_with_relay(&relay_url);
    let conv_id = open_chat(&state, "u_cut", "cut@hf").await;

    let body = form(&[("content", "Stream then die"), ("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/stream"),
            &body,
            Some(("u_cut", "cut@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let sse = String::from_utf8_lossy(&bytes).to_string();
    // The tokens that DID arrive were forwarded before the break.
    assert!(
        sse.contains("\"t\":\"Partial \""),
        "first partial token forwarded"
    );
    assert!(
        sse.contains("\"t\":\"answer\""),
        "second partial token forwarded"
    );

    // History is NEVER lost: the accumulated partial text is persisted with a clear interruption
    // note, so chat.js's reload shows the sanitized render.
    let (_, hbody) = call(
        &state,
        get_auth(&format!("/api/conversations/{conv_id}"), "u_cut", "cut@hf"),
    )
    .await;
    let v: serde_json::Value = serde_json::from_str(&hbody).unwrap();
    let messages = v["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "user + partial assistant turn persisted");
    let reply = messages[1]["content"].as_str().unwrap();
    assert!(
        reply.contains("Partial answer"),
        "accumulated partial text kept: {reply}"
    );
    assert!(
        reply.contains("interrupted"),
        "interruption is made explicit: {reply}"
    );
}

// ---------------------------------------------------------------------------
// mock Relay servers (native SSE pass-through + a truncated mid-stream break)
// ---------------------------------------------------------------------------

/// Spawn a mock Relay on an ephemeral port that answers `POST /v1/chat/completions` with `body` as
/// a `text/event-stream` (a complete, well-formed native SSE stream). Returns its endpoint URL.
async fn spawn_relay_sse(body: &'static str) -> String {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(move || async move { ([(header::CONTENT_TYPE, "text/event-stream")], body) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    format!("http://{addr}/v1/chat/completions")
}

/// Spawn a raw mock Relay that writes a 200 + two SSE content deltas, then CLOSES the socket before
/// satisfying its declared `Content-Length` — so the client's body stream yields a mid-stream error
/// after the partial content. Returns its endpoint URL.
async fn spawn_relay_truncated() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((mut sock, _)) = listener.accept().await {
            // Drain the request head so the client's write completes.
            let mut scratch = [0u8; 1024];
            let _ = sock.read(&mut scratch).await;
            let head = "HTTP/1.1 200 OK\r\n\
                        Content-Type: text/event-stream\r\n\
                        Content-Length: 100000\r\n\r\n";
            let partial = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Partial \"},\"finish_reason\":null}]}\n\n\
data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":null}]}\n\n";
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(partial.as_bytes()).await;
            let _ = sock.flush().await;
            // Let the client read the partial body, then drop WITHOUT the promised bytes -> the body
            // stream errors mid-way.
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(sock);
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    format!("http://{addr}/v1/chat/completions")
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
