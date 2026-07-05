//! End-to-end HTTP flow for the conversation-management deepen: pin/unpin, per-conversation persona
//! (customize + presets), and the Markdown transcript export — all over the in-memory store (NO
//! database, NO live Relay).
//!
//! Drives the real `app` router via `tower::oneshot`, exactly like `tests/chat_flow.rs`. The Relay
//! endpoint points at a dead local port so sends degrade to the persisted "unavailable" note. Covers:
//! the owner-scope + CSRF guards on each new write, that pinned conversations float to the top of the
//! sidebar, that a persona (free-text and preset) round-trips, and that the export is owner-scoped and
//! served as an INERT download (never executed markup).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, Response, StatusCode};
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
async fn pin_floats_conversation_and_guards() {
    let state = test_state();

    // Two chats for the same user; conv_b is created second, so it is the more-recent one.
    let conv_a = open_chat(&state, "u_pat", "pat@hf").await;
    let conv_b = open_chat(&state, "u_pat", "pat@hf").await;

    // Before pinning: pure recency — the newer conv_b leads in the sidebar.
    let (_, body) = call(&state, get_auth("/", "u_pat", "pat@hf")).await;
    assert!(
        body.find(&conv_b) < body.find(&conv_a),
        "newest conversation leads before any pin"
    );

    // Pin the OLDER conv_a (guarded write): it must now float above conv_b.
    let b = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_a}/pin"),
            &b,
            Some(("u_pat", "pat@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "pin redirects");

    let (_, body) = call(&state, get_auth("/", "u_pat", "pat@hf")).await;
    assert!(
        body.find(&conv_a) < body.find(&conv_b),
        "pinned conversation floats to the top of the sidebar"
    );
    assert!(
        body.contains("conv-item__pin"),
        "pinned row shows the pin glyph"
    );
    // The JSON view reflects the flag.
    assert_eq!(conv_json(&state, &conv_a, "u_pat").await["pinned"], true);

    // Toggle again: unpinned, recency restored.
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_a}/pin"),
            &b,
            Some(("u_pat", "pat@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, body) = call(&state, get_auth("/", "u_pat", "pat@hf")).await;
    assert!(
        body.find(&conv_b) < body.find(&conv_a),
        "unpin restores recency"
    );
    assert_eq!(conv_json(&state, &conv_a, "u_pat").await["pinned"], false);

    // --- guards -------------------------------------------------------------
    // Non-owner cannot pin (404, no existence leak).
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_a}/pin"),
            &b,
            Some(("u_evil", "e@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot pin");

    // CSRF mismatch is rejected.
    let bad = form(&[("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv_a}/pin"),
            &bad,
            Some(("u_pat", "pat@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "pin needs CSRF");
}

#[tokio::test]
async fn customize_sets_persona_and_presets() {
    let state = test_state();
    let conv = open_chat(&state, "u_quinn", "quinn@hf").await;

    // Default: no persona.
    assert_eq!(
        conv_json(&state, &conv, "u_quinn").await["system_prompt"],
        ""
    );

    // Free-text persona round-trips.
    let b = form(&[
        ("system_prompt", "Talk like a pirate."),
        ("csrf_token", CSRF),
    ]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/customize"),
            &b,
            Some(("u_quinn", "quinn@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "customize redirects");
    assert_eq!(
        conv_json(&state, &conv, "u_quinn").await["system_prompt"],
        "Talk like a pirate."
    );

    // The persona/knowledge menu + presets render on the page.
    let (_, body) = call(
        &state,
        get_auth(&format!("/?c={conv}"), "u_quinn", "quinn@hf"),
    )
    .await;
    assert!(
        body.contains(r#"class="menu menu--controls""#),
        "controls menu present"
    );
    assert!(
        body.contains(r#"class="customize__form""#),
        "customize form present"
    );
    assert!(body.contains(">Concise<"), "preset button present");
    assert!(body.contains(">Code reviewer<"), "preset button present");

    // Applying a preset id resolves the preset text server-side.
    let b = form(&[("preset", "concise"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/customize"),
            &b,
            Some(("u_quinn", "quinn@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let persona = conv_json(&state, &conv, "u_quinn").await["system_prompt"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        persona.starts_with("Answer as briefly"),
        "preset text applied: {persona}"
    );

    // An unknown preset id is rejected.
    let b = form(&[("preset", "nope"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/customize"),
            &b,
            Some(("u_quinn", "quinn@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "unknown preset rejected");

    // Clearing (empty system_prompt) restores the default behavior.
    let b = form(&[("system_prompt", "   "), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/customize"),
            &b,
            Some(("u_quinn", "quinn@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(
        conv_json(&state, &conv, "u_quinn").await["system_prompt"],
        ""
    );

    // --- guards -------------------------------------------------------------
    let bad = form(&[("system_prompt", "hijack"), ("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/customize"),
            &bad,
            Some(("u_quinn", "quinn@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "customize needs CSRF");

    let b = form(&[("system_prompt", "hijack"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/customize"),
            &b,
            Some(("u_evil", "e@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "non-owner cannot customize");
}

#[tokio::test]
async fn export_markdown_owner_scoped_and_inert() {
    let state = test_state();
    let conv = open_chat(&state, "u_rex", "rex@hf").await;

    // One user turn carrying HTML-active characters (Relay down -> persisted note is the reply).
    let msg = "Explain <script>alert(1)</script> please";
    let b = form(&[("content", msg), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/messages"),
            &b,
            Some(("u_rex", "rex@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    // Owner export: 200 + inert download headers + a well-formed Markdown transcript.
    let resp = oneshot_full(
        &state,
        get_auth(
            &format!("/api/conversations/{conv}/export"),
            "u_rex",
            "rex@hf",
        ),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let ctype = header_str(&resp, header::CONTENT_TYPE);
    assert!(
        ctype.starts_with("text/markdown"),
        "served as markdown, got {ctype}"
    );
    assert!(!ctype.contains("text/html"), "never text/html");
    assert_eq!(
        header_str(&resp, "x-content-type-options"),
        "nosniff",
        "sniff-proofed"
    );
    assert!(
        header_str(&resp, header::CONTENT_DISPOSITION).contains("attachment"),
        "downloaded as an attachment, not rendered"
    );

    let md = body_string(resp).await;
    assert!(md.starts_with("# "), "markdown title heading first");
    assert!(md.contains("## You"), "user section labeled");
    assert!(md.contains("## Familiar"), "assistant section labeled");
    // The raw user content is preserved verbatim; the download headers keep it inert (never run).
    assert!(
        md.contains("<script>alert(1)</script>"),
        "content round-trips into the transcript"
    );

    // --- guards -------------------------------------------------------------
    let resp = oneshot_full(
        &state,
        get_auth(
            &format!("/api/conversations/{conv}/export"),
            "u_evil",
            "e@hf",
        ),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::NOT_FOUND,
        "non-owner cannot export"
    );

    // No identity -> 401.
    let resp = oneshot_full(
        &state,
        Request::builder()
            .uri(format!("/api/conversations/{conv}/export"))
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "no SSO identity -> 401"
    );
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
    (status, body_string(resp).await)
}

async fn oneshot_full(state: &AppState, req: Request<Body>) -> Response<Body> {
    app(state.clone()).oneshot(req).await.unwrap()
}

fn header_str(resp: &Response<Body>, name: impl axum::http::header::AsHeaderName) -> String {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

async fn body_string(resp: Response<Body>) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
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
