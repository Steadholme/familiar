//! HTTP handlers + shared server-render helpers.
//!
//! `health` is the unauthenticated liveness probe; `chat` carries the SSO-gated conversation UI and
//! the message/Relay flow.
//!
//! The shared design tokens / CSS are embedded (via `include_str!`) and inlined into every page,
//! matching the estate's Odyssey design language (the same tokens as the portal): light neutral
//! canvas, white hairline-bordered surfaces, one restrained indigo accent, self-hosted Inter.

pub mod chat;
pub mod health;

use axum::http::StatusCode;

/// Embedded design system, inlined into each rendered page's `<style>`.
pub const APP_CSS: &str = include_str!("../../static/app.css");

/// Cross-subdomain gateway logout (Familiar lives at ami.w33d.xyz; the IdP is at id.w33d.xyz).
pub const LOGOUT_URL: &str = "https://sso.w33d.xyz/_gw/auth/logout";

/// The HOLDFAST shield glyph (small, for the app-bar brand lockup).
pub const SHIELD_SVG: &str = r##"<svg viewBox="0 0 48 48" fill="none" xmlns="http://www.w3.org/2000/svg"><defs><linearGradient id="hf-shield-sm" x1="8" y1="4" x2="40" y2="44" gradientUnits="userSpaceOnUse"><stop stop-color="#818CF8"/><stop offset="1" stop-color="#4F46E5"/></linearGradient></defs><path d="M24 4 8 9.5V22c0 11 7 17.4 16 21.5C33 39.4 40 33 40 22V9.5L24 4Z" fill="url(#hf-shield-sm)"/><rect x="20" y="19" width="8" height="13" rx="1" fill="#fff" fill-opacity="0.92"/><path d="M20 19v-2.5a4 4 0 0 1 8 0V19" stroke="#fff" stroke-width="2" stroke-opacity="0.92" fill="none"/></svg>"##;

/// A subtle two-item pill nav letting the user move between the two surfaces of this single Relay
/// console: Chat (`/`) and Flows (`/flows`). `active` is `"chat"` or `"flows"`; the active item is
/// highlighted. Rendered on both surfaces; styled with the shared Odyssey kit tokens.
pub fn surface_nav(active: &str) -> String {
    let item = |href: &str, label: &str, key: &str| {
        let cls = if active == key {
            "surface-nav__item surface-nav__item--active"
        } else {
            "surface-nav__item"
        };
        let current = if active == key {
            " aria-current=\"page\""
        } else {
            ""
        };
        format!("<a class=\"{cls}\" href=\"{href}\"{current}>{label}</a>")
    };
    format!(
        "<nav class=\"surface-nav\" aria-label=\"Console surfaces\">{}{}</nav>",
        item("/", "Chat", "chat"),
        item("/flows", "Flows", "flows"),
    )
}

/// Minimal HTML escaping for text/attribute interpolation (defense-in-depth on every field).
pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Render the shared app-bar: shield + HOLDFAST wordmark on the left; the page title, an "All apps"
/// link back to the apex portal, the signed-in user chip (avatar initial + email), and a gateway
/// Logout link on the right. A blank/placeholder `email` (e.g. on a no-session error page) omits the
/// user chip, leaving just the All-apps link.
pub fn topbar(page_title: &str, email: &str) -> String {
    let chip = match email {
        e if !e.is_empty() && e != "—" => {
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
        r#"<header class="topbar">
  <div class="topbar__inner">
    <a class="brand" href="/" aria-label="HOLDFAST Familiar">
      <span class="brand__glyph" aria-hidden="true">{shield}</span>
      <span class="brand__word">HOLDFAST</span>
      <span class="brand__product">Familiar</span>
    </a>
    <div class="topbar__right">
      <span class="topbar__title">{title}</span>
      <a class="allapps" href="https://w33d.xyz" title="All apps"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/></svg>All apps</a>
      {chip}
      <a class="btn btn-ghost btn-sm" href="{logout}">Log out</a>
    </div>
  </div>
</header>"#,
        shield = SHIELD_SVG,
        title = esc(page_title),
        chip = chip,
        logout = LOGOUT_URL,
    )
}

/// Format epoch seconds as a compact UTC stamp `Mon D, HH:MM` (e.g. `Jun 30, 14:05`). std `time`
/// only, no extra C deps.
pub fn fmt_time(secs: i64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(secs) {
        Ok(dt) => format!(
            "{} {}, {:02}:{:02}",
            month_abbr(dt.month()),
            dt.day(),
            dt.hour(),
            dt.minute()
        ),
        Err(_) => secs.to_string(),
    }
}

fn month_abbr(m: time::Month) -> &'static str {
    use time::Month::*;
    match m {
        January => "Jan",
        February => "Feb",
        March => "Mar",
        April => "Apr",
        May => "May",
        June => "Jun",
        July => "Jul",
        August => "Aug",
        September => "Sep",
        October => "Oct",
        November => "Nov",
        December => "Dec",
    }
}

/// A small, branded HTML error page (used by [`crate::error::AppError`]).
pub fn error_page(status: StatusCode, message: &str) -> String {
    let code = status.as_u16();
    let reason = status.canonical_reason().unwrap_or("Error");
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light">
<title>{code} {reason} · Familiar</title><style>{css}</style></head>
<body class="page-reading">
{topbar}
<main class="reader">
  <div class="error-card">
    <div class="error-card__code">{code}</div>
    <h1 class="error-card__title">{reason}</h1>
    <p class="error-card__msg">{msg}</p>
    <a class="btn btn-primary" href="/">Back to Familiar</a>
  </div>
</main>
</body></html>"#,
        css = APP_CSS,
        topbar = topbar("Familiar", "—"),
        code = code,
        reason = esc(reason),
        msg = esc(message),
    )
}
