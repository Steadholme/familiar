//! End-to-end flow for prompt library, public conversation shares, and lightweight conversation
//! knowledge over the in-memory store (NO database, NO live Relay).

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
async fn prompt_library_crud_owner_scoped_and_available_in_composer() {
    let state = test_state();
    let conv = open_chat(&state, "u_prompt", "prompt@hf").await;

    let (status, body) = call(
        &state,
        get_auth_with_language("/prompts", "u_prompt", "prompt@hf", "ja-JP, en;q=0.5"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Prompt library"));
    assert!(body.contains("__Host-csrf") || body.contains("csrf_token"));
    assert!(body.contains(r#"<html lang="ja">"#));
    assert!(body.contains(r#"href="/_gw/lang?to=ja" aria-current="true""#));

    let bad = form(&[
        ("title", "Incident"),
        ("body", "Summarize <b>this</b>."),
        ("csrf_token", "WRONG"),
    ]);
    let (status, _) = call(
        &state,
        post_csrf("/api/prompts", &bad, Some(("u_prompt", "prompt@hf"))),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "create needs CSRF");

    let good = form(&[
        ("title", "Incident summary"),
        ("body", "Summarize <b>this</b>."),
        ("csrf_token", CSRF),
    ]);
    let (status, _) = call(
        &state,
        post_csrf("/api/prompts", &good, Some(("u_prompt", "prompt@hf"))),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let (status, body) = call(&state, get_auth("/prompts", "u_prompt", "prompt@hf")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Incident summary"));
    assert!(body.contains("Summarize &lt;b&gt;this&lt;/b&gt;."));
    let prompt_id = extract_between(&body, "/api/prompts/", "\"");

    let (_, chat) = call(
        &state,
        get_auth(&format!("/?c={conv}"), "u_prompt", "prompt@hf"),
    )
    .await;
    assert!(
        chat.contains("prompt-picker__select"),
        "composer has saved-prompt picker"
    );
    assert!(
        chat.contains("Summarize &lt;b&gt;this&lt;/b&gt;."),
        "prompt body is stored as escaped text for textContent insertion"
    );

    let update = form(&[
        ("title", "Updated prompt"),
        ("body", "Use bullet points."),
        ("csrf_token", CSRF),
    ]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/prompts/{prompt_id}"),
            &update,
            Some(("u_prompt", "prompt@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, body) = call(&state, get_auth("/prompts", "u_prompt", "prompt@hf")).await;
    assert!(body.contains("Updated prompt"));
    assert!(body.contains("Use bullet points."));

    let delete_body = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/prompts/{prompt_id}/delete"),
            &delete_body,
            Some(("u_evil", "evil@hf")),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "non-owner cannot delete prompt"
    );

    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/prompts/{prompt_id}/delete"),
            &delete_body,
            Some(("u_prompt", "prompt@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let (_, body) = call(&state, get_auth("/prompts", "u_prompt", "prompt@hf")).await;
    assert!(!body.contains("Updated prompt"));
}

#[tokio::test]
async fn conversation_knowledge_round_trips_and_is_guarded() {
    let state = test_state();
    let conv = open_chat(&state, "u_know", "know@hf").await;

    let body = form(&[
        ("knowledge", "Cluster: <prod>\nOwner: SRE"),
        ("csrf_token", CSRF),
    ]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/knowledge"),
            &body,
            Some(("u_know", "know@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let json = conv_json(&state, &conv, "u_know").await;
    assert_eq!(json["knowledge"], "Cluster: <prod>\nOwner: SRE");

    let (_, page) = call(
        &state,
        get_auth(&format!("/?c={conv}"), "u_know", "know@hf"),
    )
    .await;
    assert!(page.contains("Knowledge"));
    assert!(page.contains("Cluster: &lt;prod&gt;"));

    let bad = form(&[("knowledge", "hijack"), ("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/knowledge"),
            &bad,
            Some(("u_know", "know@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "knowledge needs CSRF");

    let hijack = form(&[("knowledge", "hijack"), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/knowledge"),
            &hijack,
            Some(("u_evil", "evil@hf")),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "non-owner cannot set knowledge"
    );

    let clear = form(&[("knowledge", "   "), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/knowledge"),
            &clear,
            Some(("u_know", "know@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(conv_json(&state, &conv, "u_know").await["knowledge"], "");
}

#[tokio::test]
async fn public_share_snapshot_is_no_sso_escaped_and_revocable() {
    let state = test_state();
    let conv = open_chat(&state, "u_share", "share@hf").await;
    let msg = "Show <script>alert(1)</script> and **markdown**";
    let body = form(&[("content", msg), ("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/messages"),
            &body,
            Some(("u_share", "share@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let bad = form(&[("csrf_token", "WRONG")]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/share"),
            &bad,
            Some(("u_share", "share@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "share create needs CSRF");

    let good = form(&[("csrf_token", CSRF)]);
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/share"),
            &good,
            Some(("u_share", "share@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let (_, owner_page) = call(
        &state,
        get_auth(&format!("/?c={conv}"), "u_share", "share@hf"),
    )
    .await;
    assert!(owner_page.contains(r#"class="menu menu--share""#));
    assert!(owner_page.contains("Create share link"));
    let share_path = extract_between(&owner_page, "/share/", "\"");
    let share_path = format!("/share/{share_path}");

    let (status, public_body) = call(&state, get_with_language(&share_path, "zh-CN")).await;
    assert_eq!(status, StatusCode::OK, "public share does not require SSO");
    assert!(public_body.contains("Familiar share"));
    assert!(public_body.contains(r#"<html lang="zh-Hans">"#));
    assert!(public_body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(
        !public_body.contains("<script>alert(1)</script>"),
        "public share escapes all message text"
    );
    assert!(
        !public_body.contains("<strong>markdown</strong>"),
        "public share is text-only"
    );
    assert!(
        !public_body.contains("Log out"),
        "public page has no account menu"
    );

    let token = share_path.trim_start_matches("/share/").to_string();
    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/shares/{token}/revoke"),
            &good,
            Some(("u_evil", "evil@hf")),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "non-owner cannot revoke share"
    );

    let (status, _) = call(
        &state,
        post_csrf(
            &format!("/api/conversations/{conv}/shares/{token}/revoke"),
            &good,
            Some(("u_share", "share@hf")),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER);

    let (status, error_body) = call(&state, get_with_language(&share_path, "ja-JP")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "revoked share is gone");
    assert!(error_body.contains(r#"<html lang="ja">"#));
    assert!(error_body.contains(r#"href="/_gw/lang?to=ja" aria-current="true""#));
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

async fn body_string(resp: Response<Body>) -> String {
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8_lossy(&bytes).to_string()
}

fn get_with_language(uri: &str, accept_language: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::ACCEPT_LANGUAGE, accept_language)
        .body(Body::empty())
        .unwrap()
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

fn extract_between(body: &str, start_marker: &str, end_marker: &str) -> String {
    let start = body.find(start_marker).expect("start marker present") + start_marker.len();
    let rest = &body[start..];
    let end = rest.find(end_marker).expect("end marker present");
    rest[..end].to_string()
}
