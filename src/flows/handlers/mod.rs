//! Flows HTTP handlers + the flows-local server-render helpers.
//!
//! - [`console`] — the SSO console at `/flows`: flows list, create-flow editor, run a flow, recent
//!   runs.
//! - [`runs`] — a single run's transcript at `/flows/run/{id}` (each step's prompt + completion).
//!
//! These keep cascade's own page/error shells and small render helpers, but REUSE Familiar's shared
//! [`crate::handlers::app_css`], [`crate::handlers::esc`], and the shared v2 [`crate::handlers::appbar`]
//! (so the chrome is identical across surfaces) — the CSS is never duplicated. All producer-supplied
//! text (flow names, prompts, completions) is HTML-escaped on render — the console injects NO raw HTML.

pub mod console;
pub mod runs;

use axum::http::header;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};

use crate::flows::model::{STATUS_DEGRADED, STATUS_DONE, STATUS_RUNNING};
use crate::handlers::{appbar, esc};

/// Branded page + error shells (flows-specific; the chat surface keeps its own templates).
const PAGE_HTML: &str = include_str!("../../../templates/flows.html");
const ERROR_HTML: &str = include_str!("../../../templates/flows_error.html");

/// Application errors for the flows surface, rendered as branded HTML pages.
///
/// The flows console is browser-facing, so a failure renders the enterprise error page (same
/// app-bar + design tokens) rather than a JSON envelope. A Relay failure during a run is NOT a
/// `FlowError` — it is captured as a `degraded` run and rendered normally (see [`crate::flows::
/// engine`]).
#[derive(Debug, thiserror::Error)]
pub enum FlowError {
    /// Malformed/rejected request (CSRF mismatch, invalid DSL, empty name).
    #[error("bad_request: {0}")]
    BadRequest(String),

    /// No such resource (flow id, run id) — or not owned by the caller.
    #[error("not_found: {0}")]
    NotFound(String),

    /// Per-user run rate limit tripped.
    #[error("rate_limited: {0}")]
    RateLimited(String),

    /// Unexpected internal failure (store I/O).
    #[error("server_error: {0}")]
    Internal(String),
}

impl FlowError {
    /// Map to `(status, heading, message)` for the rendered error page.
    fn parts(&self) -> (StatusCode, &'static str, String) {
        match self {
            FlowError::BadRequest(d) => (StatusCode::BAD_REQUEST, "Request rejected", d.clone()),
            FlowError::NotFound(d) => (StatusCode::NOT_FOUND, "Not found", d.clone()),
            FlowError::RateLimited(d) => (StatusCode::TOO_MANY_REQUESTS, "Slow down", d.clone()),
            FlowError::Internal(d) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Something went wrong",
                d.clone(),
            ),
        }
    }
}

impl IntoResponse for FlowError {
    fn into_response(self) -> Response {
        let (status, heading, message) = self.parts();
        render_error(
            status,
            heading,
            &message,
            None,
            crate::request_locale(),
            "light",
        )
        .into_response()
    }
}

/// Store failures collapse to a 500 server_error.
impl From<crate::flows::store::FlowStoreError> for FlowError {
    fn from(e: crate::flows::store::FlowStoreError) -> Self {
        FlowError::Internal(e.to_string())
    }
}

/// Format epoch seconds as a compact UTC timestamp `YYYY-MM-DD HH:MM:SSZ`.
pub fn fmt_ts(secs: i64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(secs) {
        Ok(dt) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z",
            dt.year(),
            dt.month() as u8,
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second()
        ),
        Err(_) => secs.to_string(),
    }
}

/// First `n` characters of an id/string, for compact display.
pub fn short(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Render the shared HTML page shell with the app-bar + cross-surface nav. `title` is the app-bar
/// page label, `email` the signed-in identity (shown when known), `body` the already-escaped main
/// content HTML.
pub fn page(
    title: &str,
    email: Option<&str>,
    locale: odyssey::Locale,
    theme: &str,
    model: &str,
    body: &str,
) -> String {
    PAGE_HTML
        .replace("{{LANG}}", locale.bcp47())
        .replace("{{THEME}}", odyssey::html_theme_attr(theme))
        .replace("{{COLOR_SCHEME}}", odyssey::color_scheme_meta(theme))
        .replace(
            "{{APPBAR}}",
            &appbar("flows", email.unwrap_or(""), theme, locale, model),
        )
        .replace("{{TITLE}}", &esc(title))
        .replace("{{BODY}}", body)
}

/// Wrap a rendered page in an HTML response that also (re)sets the CSRF cookie.
pub fn html_with_csrf(status: StatusCode, body: String, csrf: &str) -> Response {
    (
        status,
        [(header::SET_COOKIE, crate::auth::csrf_cookie(csrf))],
        Html(body),
    )
        .into_response()
}

/// A `303 See Other` redirect (post/redirect/get).
pub fn redirect(location: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(header::LOCATION, location.to_string())],
    )
        .into_response()
}

/// Render the branded error page (used by [`FlowError`]).
pub fn render_error(
    status: StatusCode,
    heading: &str,
    message: &str,
    email: Option<&str>,
    locale: odyssey::Locale,
    theme: &str,
) -> (StatusCode, Html<String>) {
    let body = ERROR_HTML
        .replace("{{LANG}}", locale.bcp47())
        .replace("{{THEME}}", odyssey::html_theme_attr(theme))
        .replace("{{COLOR_SCHEME}}", odyssey::color_scheme_meta(theme))
        // The error page has no request state, and a model pill is not a fact
        // about a failure — the bar renders without it.
        .replace(
            "{{APPBAR}}",
            &appbar("flows", email.unwrap_or(""), theme, locale, ""),
        )
        .replace("{{STATUS}}", &status.as_u16().to_string())
        .replace("{{HEADING}}", &esc(heading))
        .replace("{{MESSAGE}}", &esc(message));
    (status, Html(body))
}

/// A small status pill for a run (`done` green, `degraded` amber, `running` neutral).
pub fn status_badge(status: &str) -> String {
    let class = match status {
        STATUS_DONE => "state-badge--open",
        STATUS_DEGRADED => "state-badge--degraded",
        STATUS_RUNNING => "state-badge--running",
        _ => "state-badge--closed",
    };
    format!(
        "<span class=\"state-badge {class}\">{label}</span>",
        label = esc(status)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_badge_classes() {
        assert!(status_badge("done").contains("state-badge--open"));
        assert!(status_badge("degraded").contains("state-badge--degraded"));
        assert!(status_badge("running").contains("state-badge--running"));
    }

    #[test]
    fn page_shell_uses_locale_and_language_switcher() {
        let html = page(
            "Flows",
            Some("user@example.test"),
            odyssey::Locale::Ja,
            "light",
            "hf-sovereign",
            "<p>body</p>",
        );

        assert!(html.contains(r#"<html lang="ja">"#));
        assert!(html.contains(r#"href="/_gw/lang?to=ja" aria-current="true""#));
    }
}
