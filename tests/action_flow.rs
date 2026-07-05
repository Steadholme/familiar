//! End-to-end HTTP flow for the assistant ACTION tools (confirm-before-commit) over the in-memory
//! store (NO database, NO live Relay).
//!
//! Drives the real `app` router via `tower::oneshot`. Relay is pointed at a dead local port so the
//! drafting call fails fast and the deterministic fallback body is used (the proposal still renders).
//! Covers: intent routing into a persisted proposal + confirm card, the confirm redirect to the
//! prefilled sibling deep link, dismiss, ownership isolation, and the CSRF guard — plus a check that
//! an ordinary chat message does NOT propose an action.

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

/// State whose Relay URL points at a dead local port: the drafting call fails fast, so the action
/// uses its deterministic fallback body.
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
async fn blog_action_proposed_confirmed_and_committed_through_link() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_al", "al@hf").await;

    // A `/blog` slash-command is PROPOSED, not chatted.
    let body = form(&[
        ("content", "/blog the estate topology"),
        ("csrf_token", CSRF),
    ]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_al", "al@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // The thread renders the confirm card + the drafted deep link (prefilled, escaped `&amp;`).
    let (status, body) = call(&state, get_auth(&format!("/?c={conv_id}"), "u_al", "al@hf")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Proposed blog post"), "confirm card rendered");
    assert!(body.contains("the estate topology"), "drafted title shown");
    assert!(
        body.contains("https://blog.w33d.xyz/new?title=the%20estate%20topology"),
        "prefilled sibling deep link present"
    );
    assert!(
        body.contains("Confirm &amp; open in Inkwell"),
        "confirm button targets the blog app"
    );
    // The assistant narration turn is persisted too.
    assert!(
        body.contains("I drafted a blog post"),
        "narration turn shown"
    );

    // JSON history: user turn + the assistant narration (the proposal is stored separately).
    let msgs = messages(&state, &conv_id, "u_al").await;
    assert_eq!(msgs.len(), 2, "user + assistant narration");
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");

    let action_id = extract_action_id(&body);

    // Confirm without CSRF -> 401 (local write is CSRF-guarded).
    let bad = form(&[("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/actions/{action_id}/confirm"),
            &bad,
            Some(("u_al", "al@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "confirm needs CSRF");

    // A non-owner cannot confirm — 404, no existence leak.
    let good = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/actions/{action_id}/confirm"),
            &good,
            Some(("u_evil", "evil@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot confirm");

    // Owner confirms: 303 -> the sibling compose deep link (the real commit happens there).
    let good = form(&[("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/actions/{action_id}/confirm"),
            &good,
            Some(("u_al", "al@hf")),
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
    assert!(
        location.starts_with("https://blog.w33d.xyz/new?title=the%20estate%20topology"),
        "confirm bounces to the prefilled sibling compose form, got {location}"
    );
    assert!(location.contains("&body="), "body prefilled too");

    // Once confirmed, the card is no longer pending.
    let (_, body) = call(&state, get_auth(&format!("/?c={conv_id}"), "u_al", "al@hf")).await;
    assert!(
        !body.contains("Proposed blog post"),
        "confirmed action no longer renders a pending card"
    );
}

#[tokio::test]
async fn schedule_and_mail_actions_build_expected_links() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_dana", "dana@hf").await;

    // Schedule with an explicit time slot.
    let body = form(&[
        ("content", "/schedule 2026-07-02 09:00 | Standup"),
        ("csrf_token", CSRF),
    ]);
    call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_dana", "dana@hf")),
        ),
    )
    .await;

    // Mail with a recipient + subject.
    let body = form(&[
        ("content", "/mail alice@w33d.xyz | Q3 numbers"),
        ("csrf_token", CSRF),
    ]);
    call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_dana", "dana@hf")),
        ),
    )
    .await;

    let (status, body) = call(
        &state,
        get_auth(&format!("/?c={conv_id}"), "u_dana", "dana@hf"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Proposed calendar event"));
    assert!(body.contains("Proposed email"));
    assert!(
        body.contains("https://cal.w33d.xyz/new?title=Standup&amp;starts_at=2026-07-02%2009%3A00"),
        "calendar deep link prefilled with starts_at"
    );
    assert!(
        body.contains("When: 2026-07-02 09:00"),
        "schedule meta line"
    );
    assert!(
        body.contains("https://mail.w33d.xyz/compose?to=alice%40w33d.xyz&amp;subject=Q3%20numbers"),
        "mail deep link prefilled with to + subject"
    );
    assert!(body.contains("To: alice@w33d.xyz"), "mail meta line");
}

#[tokio::test]
async fn action_can_be_dismissed() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_ida", "ida@hf").await;

    let body = form(&[
        ("content", "draft a blog post about the migration"),
        ("csrf_token", CSRF),
    ]);
    call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_ida", "ida@hf")),
        ),
    )
    .await;

    let (_, body) = call(
        &state,
        get_auth(&format!("/?c={conv_id}"), "u_ida", "ida@hf"),
    )
    .await;
    assert!(
        body.contains("Proposed blog post"),
        "NL intent proposed a card"
    );
    let action_id = extract_action_id(&body);

    // Dismiss: 303 back to the thread.
    let good = form(&[("csrf_token", CSRF)]);
    let resp = app(state.clone())
        .oneshot(post_csrf(
            &format!("/api/conversations/{conv_id}/actions/{action_id}/dismiss"),
            &good,
            Some(("u_ida", "ida@hf")),
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        resp.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some(format!("/?c={conv_id}").as_str())
    );

    let (_, body) = call(
        &state,
        get_auth(&format!("/?c={conv_id}"), "u_ida", "ida@hf"),
    )
    .await;
    assert!(
        !body.contains("Proposed blog post"),
        "dismissed card is gone"
    );
}

#[tokio::test]
async fn ordinary_message_is_not_proposed_as_an_action() {
    let state = test_state();
    let conv_id = open_chat(&state, "u_bo", "bo@hf").await;

    // No action keyword -> normal chat (Relay down -> graceful note), NO action card.
    let body = form(&[
        ("content", "what is the estate topology?"),
        ("csrf_token", CSRF),
    ]);
    call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_id}/messages"),
            &body,
            Some(("u_bo", "bo@hf")),
        ),
    )
    .await;

    let (_, body) = call(&state, get_auth(&format!("/?c={conv_id}"), "u_bo", "bo@hf")).await;
    // `/actions/` only appears in a rendered confirm form, never in the inlined CSS.
    assert!(!body.contains("/actions/"), "no action proposed");
    assert!(!body.contains("Proposed blog post"), "no confirm card");
    assert!(
        body.contains("temporarily unavailable"),
        "normal chat degrade path"
    );
}

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Extract the first proposed action id from a rendered thread (`/actions/{id}/confirm`).
fn extract_action_id(body: &str) -> String {
    let marker = "/actions/";
    let start = body.find(marker).expect("action card present") + marker.len();
    let rest = &body[start..];
    let end = rest.find('/').expect("action id terminator");
    rest[..end].to_string()
}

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
