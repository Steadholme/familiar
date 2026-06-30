//! Flows HTTP handlers + the flows-local server-render helpers.
//!
//! - [`console`] — the SSO console at `/flows`: flows list, create-flow editor, run a flow, recent
//!   runs.
//! - [`runs`] — a single run's transcript at `/flows/run/{id}` (each step's prompt + completion).
//!
//! These keep cascade's own page/error shells and small render helpers, but REUSE Familiar's shared
//! [`crate::handlers::APP_CSS`], [`crate::handlers::esc`], [`crate::handlers::SHIELD_SVG`], and
//! [`crate::handlers::LOGOUT_URL`] — the CSS is never duplicated. All producer-supplied text (flow
//! names, prompts, completions) is HTML-escaped on render — the console injects NO raw HTML.

pub mod console;
pub mod runs;

use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::http::header;

use crate::flows::model::{STATUS_DEGRADED, STATUS_DONE, STATUS_RUNNING};
use crate::handlers::{esc, surface_nav, APP_CSS, LOGOUT_URL, SHIELD_SVG};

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
        render_error(status, heading, &message, None).into_response()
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
pub fn page(title: &str, email: Option<&str>, body: &str) -> String {
    PAGE_HTML
        .replace("{{CSS}}", APP_CSS)
        .replace("{{SHIELD}}", SHIELD_SVG)
        .replace("{{TITLE}}", &esc(title))
        .replace("{{USERBOX}}", &userbox(title, email))
        .replace("{{NAV}}", &surface_nav("flows"))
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

/// The right side of the app-bar: the page title, an "All apps" link back to the apex portal, a
/// user chip (avatar initial + signed-in email, when known), and the cross-subdomain logout link.
/// Shared by every flows page so the chrome stays identical across the estate.
pub fn userbox(title: &str, email: Option<&str>) -> String {
    let chip = match email {
        Some(e) if !e.is_empty() => {
            let initial = e
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_else(|| "H".to_string());
            format!(
                "<span class=\"userchip\"><span class=\"userchip__avatar\" aria-hidden=\"true\">{}</span><span class=\"user-email\">{}</span></span>",
                esc(&initial),
                esc(e),
            )
        }
        _ => String::new(),
    };
    format!(
        concat!(
            "<span class=\"topbar__title\">{title}</span>",
            "<a class=\"allapps\" href=\"https://w33d.xyz\" title=\"All apps\">",
            "<svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\">",
            "<rect x=\"3\" y=\"3\" width=\"7\" height=\"7\" rx=\"1.5\"/><rect x=\"14\" y=\"3\" width=\"7\" height=\"7\" rx=\"1.5\"/>",
            "<rect x=\"3\" y=\"14\" width=\"7\" height=\"7\" rx=\"1.5\"/><rect x=\"14\" y=\"14\" width=\"7\" height=\"7\" rx=\"1.5\"/></svg>All apps</a>",
            "{chip}",
            "<a class=\"btn btn-ghost btn-sm\" href=\"{LOGOUT_URL}\">Log out</a>",
        ),
        title = esc(title),
        chip = chip,
        LOGOUT_URL = LOGOUT_URL,
    )
}

/// Render the branded error page (used by [`FlowError`]).
pub fn render_error(
    status: StatusCode,
    heading: &str,
    message: &str,
    email: Option<&str>,
) -> (StatusCode, Html<String>) {
    let body = ERROR_HTML
        .replace("{{CSS}}", APP_CSS)
        .replace("{{SHIELD}}", SHIELD_SVG)
        .replace("{{USERBOX}}", &userbox("Flows", email))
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
}
