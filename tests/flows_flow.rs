//! End-to-end `/flows` route group over the real Familiar router (in-process via `tower::oneshot`,
//! no port bind, no DB) — the cascade flow folded into Familiar.
//!
//! Exercises the SSO console at `/flows`: create a flow (CSRF-gated), run it, and view the
//! transcript at `/flows/run/{id}`. The test points Relay at a dead local port, so every step's call
//! FAILS — which proves the core contract: a Relay failure produces a `degraded` run that still
//! renders (HTTP 200), never a 500. It also asserts the CSRF guard rejects a POST whose token does
//! not match the cookie.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use familiar::{app, auth, build_dev_state, config::Config, AppState};
use tower::ServiceExt;

/// A dev state whose Relay endpoint points at a dead port, so calls fail fast (connection refused).
fn state_with_dead_relay() -> AppState {
    let mut state = build_dev_state();
    let mut cfg: Config = (*state.config).clone();
    cfg.relay_url = "http://127.0.0.1:9/v1/chat/completions".to_string();
    state.config = Arc::new(cfg);
    state
}

/// Percent-encode a form value (every non-unreserved byte), so newlines / `{}` / `:` survive.
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn body_string(resp: axum::response::Response) -> String {
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[tokio::test]
async fn flows_console_renders() {
    let resp = app(build_dev_state())
        .oneshot(
            Request::get("/flows")
                .header("accept-language", "ja-JP, en;q=0.5")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = body_string(resp).await;
    assert!(html.contains("New flow"), "create-flow editor present");
    assert!(html.contains(r#"href="/assets/familiar-20260909.css""#));
    assert!(!html.contains("<style>"));
    // The cross-surface nav lets the user move to chat.
    assert!(html.contains("href=\"/\""), "Chat surface link present");
    assert!(
        html.contains("href=\"/flows\""),
        "Flows surface link present"
    );
    assert!(html.contains(r#"<html lang="ja">"#));
    assert!(html.contains(r#"href="/_gw/lang?to=ja" aria-current="true""#));
}

#[tokio::test]
async fn create_requires_csrf() {
    let router = app(build_dev_state());
    // No CSRF cookie -> rejected with the branded 400 page.
    let req = Request::post("/api/flows")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("accept-language", "ja-JP")
        .body(Body::from(
            "csrf_token=x&name=n&steps=a%3A%20do%20%7B%7Binput%7D%7D",
        ))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let html = body_string(resp).await;
    assert!(html.contains(r#"<html lang="ja">"#));
    assert!(html.contains(r#"href="/_gw/lang?to=ja" aria-current="true""#));
}

#[tokio::test]
async fn create_validation_rerender_uses_request_locale() {
    let router = app(build_dev_state());
    let token = auth::new_csrf_token();
    let cookie = format!("{}={token}; __Secure-lang=zh", auth::CSRF_COOKIE);
    let body = format!(
        "csrf_token={}&name={}&steps={}",
        enc(&token),
        enc(" "),
        enc("a: do {{input}}"),
    );
    let req = Request::post("/api/flows")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", cookie)
        .header("accept-language", "ja-JP")
        .body(Body::from(body))
        .unwrap();

    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let html = body_string(resp).await;
    assert!(html.contains(r#"<html lang="zh-Hans">"#));
    assert!(html.contains(r#"href="/_gw/lang?to=zh" aria-current="true""#));
}

#[tokio::test]
async fn degraded_run_never_500s_and_renders() {
    let state = state_with_dead_relay();
    let router = app(state);
    let token = auth::new_csrf_token();
    let cookie = format!("{}={token}", auth::CSRF_COOKIE);

    // 1. Create a two-step flow (CSRF cookie + matching form token).
    let steps = "echo: Say hi to {{input}}\nrepeat: Repeat this: {{echo}}";
    let create_body = format!(
        "csrf_token={}&name={}&description={}&steps={}",
        enc(&token),
        enc("greeter"),
        enc("demo flow"),
        enc(steps),
    );
    let create = Request::post("/api/flows")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", &cookie)
        .body(Body::from(create_body))
        .unwrap();
    let resp = router.clone().oneshot(create).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::SEE_OTHER,
        "create redirects on success"
    );
    assert_eq!(
        resp.headers()
            .get(axum::http::header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "/flows",
        "create redirects back to the flows console"
    );

    // 2. Find the flow id from the console listing at /flows.
    let home = router
        .clone()
        .oneshot(Request::get("/flows").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let home_html = body_string(home).await;
    assert!(home_html.contains("greeter"), "flow appears on the console");
    let flow_id = home_html
        .split("flow_")
        .nth(1)
        .map(|s| {
            format!(
                "flow_{}",
                s.chars()
                    .take_while(|c| c.is_ascii_alphanumeric())
                    .collect::<String>()
            )
        })
        .expect("a flow id is rendered");

    // 3. Run the flow. Relay is unreachable -> the handler must NOT 500; it redirects to the run.
    let run_body = format!("csrf_token={}&input={}", enc(&token), enc("world"));
    let run = Request::post(format!("/api/flows/{flow_id}/run"))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", &cookie)
        .body(Body::from(run_body))
        .unwrap();
    let run_resp = router.clone().oneshot(run).await.unwrap();
    assert_eq!(
        run_resp.status(),
        StatusCode::SEE_OTHER,
        "run redirects, never 500"
    );
    let location = run_resp
        .headers()
        .get(axum::http::header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        location.starts_with("/flows/run/run_"),
        "rebased run transcript path"
    );

    // 4. The transcript renders: degraded status, both step names, and the interpolated prompt.
    let view = router
        .clone()
        .oneshot(
            Request::get(&location)
                .header("accept-language", "zh-CN")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(view.status(), StatusCode::OK);
    let html = body_string(view).await;
    assert!(html.contains("degraded"), "run is marked degraded");
    assert!(html.contains("echo"), "step name shown");
    assert!(html.contains("repeat"), "second step name shown");
    assert!(html.contains(r#"<html lang="zh-Hans">"#));
    assert!(html.contains(r#"href="/_gw/lang?to=zh" aria-current="true""#));
    assert!(
        html.contains("Say hi to world"),
        "the run input was interpolated into the first step prompt"
    );
}

#[tokio::test]
async fn csrf_mismatch_is_rejected() {
    let router = app(build_dev_state());
    let token = auth::new_csrf_token();
    let cookie = format!("{}={token}", auth::CSRF_COOKIE);
    // Cookie present, but the submitted form token does not match -> 400.
    let body = format!(
        "csrf_token={}&name={}&steps={}",
        enc("not-the-token"),
        enc("x"),
        enc("a: do {{input}}"),
    );
    let req = Request::post("/api/flows")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("cookie", &cookie)
        .body(Body::from(body))
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "mismatched CSRF rejected"
    );
}
