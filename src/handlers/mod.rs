//! HTTP handlers + shared server-render helpers.
//!
//! `health` is the unauthenticated liveness probe; `chat` carries the SSO-gated conversation UI and
//! the message/Relay flow.
//!
//! The shared design tokens / CSS are embedded (via `include_str!`) and served as one static asset,
//! matching the estate's Odyssey design language (the same tokens as the portal): light neutral
//! canvas, white hairline-bordered surfaces, one restrained indigo accent, self-hosted Inter.

pub mod chat;
pub mod health;

use std::sync::OnceLock;

use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

/// Familiar-only CSS layered after Odyssey's canonical font, tokens, and components.
pub const SERVICE_CSS: &str = include_str!("../../static/service.css");
const CHAT_JS: &str = include_str!("../../static/chat.js");

pub const APP_CSS_PATH: &str = "/assets/familiar-20260909.css";
pub const CHAT_JS_PATH: &str = "/assets/familiar-chat-20260908.js";

static APP_CSS: OnceLock<String> = OnceLock::new();

/// Embedded design system served by the immutable stylesheet endpoint.
pub fn app_css() -> &'static str {
    APP_CSS
        .get_or_init(|| {
            let mut css = String::with_capacity(odyssey::APP_CSS.len() + SERVICE_CSS.len());
            css.push_str(odyssey::APP_CSS);
            css.push_str(SERVICE_CSS);
            css
        })
        .as_str()
}

pub async fn app_css_asset() -> Response {
    immutable_asset(app_css(), "text/css; charset=utf-8")
}

pub async fn chat_js_asset() -> Response {
    immutable_asset(CHAT_JS, "text/javascript; charset=utf-8")
}

fn immutable_asset(body: &'static str, content_type: &'static str) -> Response {
    let mut response = body.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=31536000, immutable"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

/// Cross-subdomain gateway logout (Familiar lives at ami.w33d.xyz; the IdP is at id.w33d.xyz).
pub const LOGOUT_URL: &str = "https://sso.w33d.xyz/_gw/auth/logout";

/// The Steadholme shield glyph (small, for the app-bar brand lockup).
pub const SHIELD_SVG: &str = r##"<svg viewBox="0 0 48 48" fill="none" xmlns="http://www.w3.org/2000/svg"><defs><linearGradient id="hf-shield-sm" x1="8" y1="4" x2="40" y2="44" gradientUnits="userSpaceOnUse"><stop stop-color="#818CF8"/><stop offset="1" stop-color="#4F46E5"/></linearGradient></defs><path d="M24 4 8 9.5V22c0 11 7 17.4 16 21.5C33 39.4 40 33 40 22V9.5L24 4Z" fill="url(#hf-shield-sm)"/><rect x="20" y="19" width="8" height="13" rx="1" fill="#fff" fill-opacity="0.92"/><path d="M20 19v-2.5a4 4 0 0 1 8 0V19" stroke="#fff" stroke-width="2" stroke-opacity="0.92" fill="none"/></svg>"##;

/// This deployable's per-app accent (the "Assistant" app), applied to the app-bar `.app-tile` via
/// `--app` / `--app-soft` so Familiar is distinguished by its icon colour while the rest of the v2
/// chrome stays on the shared indigo accent.
const APP_ACCENT: &str = "#db2777";
const APP_ACCENT_SOFT: &str = "#fce7f3";

/// The Assistant (Familiar) app glyph — a Lucide-style "sparkles" line icon for the app-tile.
pub const SPARKLES_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3c.5 4 1.9 5.4 6 6-4.1.6-5.5 2-6 6-.5-4-1.9-5.4-6-6 4.1-.6 5.5-2 6-6Z"/><path d="M19 14c.2 1.6.8 2.2 2.5 2.5-1.7.3-2.3.9-2.5 2.5-.2-1.6-.8-2.2-2.5-2.5 1.7-.3 2.3-.9 2.5-2.5Z"/></svg>"##;

/// Nav icon (Chat) — Lucide-style "message-square".
const CHAT_ICON_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15a2 2 0 0 1-2 2H7l-4 4V5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2z"/></svg>"##;

/// Nav icon (Flows) — Lucide-style "workflow" (two nodes joined by an elbow).
const FLOWS_ICON_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="3" width="7.5" height="7.5" rx="2"/><rect x="13.5" y="13.5" width="7.5" height="7.5" rx="2"/><path d="M6.75 10.5v3a3 3 0 0 0 3 3h3.75"/></svg>"##;

/// Nav icon (Prompts) — Lucide-style "library".
const PROMPTS_ICON_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m16 6 4 14"/><path d="M12 6v14"/><path d="M8 8v12"/><path d="M4 4v16"/></svg>"##;

/// "All apps" grid glyph — Lucide-style "layout-grid".
const GRID_ICON_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="3" width="7" height="7" rx="1.5"/><rect x="14" y="3" width="7" height="7" rx="1.5"/><rect x="3" y="14" width="7" height="7" rx="1.5"/><rect x="14" y="14" width="7" height="7" rx="1.5"/></svg>"##;

/// Account glyph — Lucide-style "user" (also the anonymous avatar fallback glyph).
const USER_ICON_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2"/><circle cx="12" cy="7" r="4"/></svg>"##;

/// Sign-out glyph — Lucide-style "log-out".
const LOGOUT_ICON_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4"/><polyline points="16 17 21 12 16 7"/><line x1="21" x2="9" y1="12" y2="12"/></svg>"##;

/// Chevron glyph for the avatar-menu button — Lucide-style "chevron-down".
const CARET_ICON_SVG: &str = r##"<svg class="usermenu__caret" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6"/></svg>"##;

/// One uppercased initial derived from the signed-in email, for the avatar. Falls back to `H`.
fn avatar_initial(email: &str) -> String {
    email
        .chars()
        .find(|c| c.is_alphanumeric())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "H".to_string())
}

/// Minimal HTML escaping for text/attribute interpolation (defense-in-depth on every field).
pub fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Resolve the display theme (`"light"`|`"dark"`|`"auto"`) from the request's `Cookie:` header via
/// Odyssey's gateway-owned `__Secure-theme`. This is display-only — it lives OUTSIDE the gateway
/// HMACs and MUST NEVER inform authn/authz/CSRF. Absent cookie → `"light"` (byte-invariant output).
pub fn theme_of(headers: &HeaderMap) -> &'static str {
    odyssey::resolve_theme(
        headers
            .get(axum::http::header::COOKIE)
            .and_then(|v| v.to_str().ok()),
    )
}

/// Resolve the display locale from the gateway language cookie, then `Accept-Language`.
/// Display-only, like [`theme_of`]: it never participates in authn/authz/CSRF decisions.
pub fn locale_of(headers: &HeaderMap) -> odyssey::Locale {
    odyssey::resolve_locale(
        headers
            .get(axum::http::header::COOKIE)
            .and_then(|v| v.to_str().ok()),
        headers
            .get(axum::http::header::ACCEPT_LANGUAGE)
            .and_then(|v| v.to_str().ok()),
    )
}

/// The estate three-state theme switcher (SSR, no JS): three `<a>` links to `/_gw/theme?to=…`.
/// `current` is the resolved theme; the matching option gets `is-active` + `aria-current="true"`.
/// The `.themeswitch` / `.themeswitch__opt` styles ship in Odyssey's vendored `APP_CSS`.
fn themeswitch(current: &str) -> String {
    let opt = |val: &str| -> (&'static str, &'static str) {
        if current == val {
            (" is-active", " aria-current=\"true\"")
        } else {
            ("", "")
        }
    };
    let (l, lc) = opt("light");
    let (d, dc) = opt("dark");
    let (a, ac) = opt("auto");
    format!(
        r##"<div class="themeswitch" role="group" aria-label="Theme">
  <a class="themeswitch__opt{l}" href="/_gw/theme?to=light" title="Light" aria-label="Light"{lc}><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4"/></svg></a>
  <a class="themeswitch__opt{d}" href="/_gw/theme?to=dark" title="Dark" aria-label="Dark"{dc}><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 3a6.5 6.5 0 0 0 9 9 9 9 0 1 1-9-9Z"/></svg></a>
  <a class="themeswitch__opt{a}" href="/_gw/theme?to=auto" title="System" aria-label="System"{ac}><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="2" y="3" width="20" height="14" rx="2"/><path d="M8 21h8M12 17v4"/></svg></a>
</div>"##
    )
}

/// Render the shared v2 app-bar for a Familiar surface.
///
/// `active` selects the highlighted nav item (`"chat"` → Chat `/`, `"flows"` → Flows `/flows`),
/// `email` is the signed-in identity, `theme` is the resolved display theme, and `locale` drives the
/// language switcher. The brand tile carries the Assistant accent + sparkles glyph
/// and links to `/`; the cross-surface nav (Chat / Flows) keeps the exact same hrefs the templates
/// already used. On the right sit an "All apps" icon button (apex portal), the theme switcher, and a
/// CSS focus-within avatar menu listing Account, All apps, and the PRESERVED gateway sign-out (same
/// [`LOGOUT_URL`]).
///
/// A blank/placeholder `email` (`""` or `"—"`, e.g. a no-session error page) still renders — the
/// avatar falls back to a static user glyph and the name is omitted, never breaking the page.
pub fn appbar(
    active: &str,
    email: &str,
    theme: &str,
    locale: odyssey::Locale,
    model: &str,
) -> String {
    let nav_item = |href: &str, label: &str, key: &str, icon: &str| {
        let (cls, current) = if active == key {
            ("appnav is-active", " aria-current=\"page\"")
        } else {
            ("appnav", "")
        };
        format!("<a class=\"{cls}\" href=\"{href}\"{current}>{icon}<span>{label}</span></a>")
    };

    let has_identity = !email.is_empty() && email != "—";
    let (avatar_html, name_html, head_html) = if has_identity {
        let initial = esc(&avatar_initial(email));
        let e = esc(email);
        (
            initial.clone(),
            format!("<span class=\"usermenu__name\">{e}</span>"),
            format!(
                "<div class=\"avatar avatar--lg\" aria-hidden=\"true\">{initial}</div><div class=\"usermenu__ident\"><b>{e}</b><span>Signed in</span></div>",
            ),
        )
    } else {
        (
            USER_ICON_SVG.to_string(),
            String::new(),
            format!(
                "<div class=\"avatar avatar--lg\" aria-hidden=\"true\">{USER_ICON_SVG}</div><div class=\"usermenu__ident\"><b>Account</b><span>Not signed in</span></div>",
            ),
        )
    };

    let model_pill = if model.is_empty() {
        String::new()
    } else {
        format!(
            "<span class=\"pill pill--model\" title=\"Answers ride this model\">{}</span>",
            esc(model)
        )
    };

    format!(
        r##"<header class="appbar">
  <a class="appbar__brand" href="/" aria-label="Steadholme Familiar">
    <span class="app-tile" style="--app:{app};--app-soft:{app_soft}" aria-hidden="true">{sparkles}</span>
    <span class="appbar__name"><b>Familiar</b><span>ami.w33d.xyz</span></span>
  </a>
  <nav class="appbar__nav" aria-label="Console surfaces">{chat_nav}{prompts_nav}{flows_nav}</nav>
  {model_pill}
  <div class="appbar__spacer"></div>
  <div class="appbar__right">
    <a class="iconbtn" href="https://w33d.xyz" title="All apps" aria-label="All apps">{grid}</a>
    {themeswitch}
    {langswitch}
    <div class="usermenu">
      <button class="usermenu__btn" type="button" aria-haspopup="true">
        <span class="avatar" aria-hidden="true">{avatar}</span>
        {name}
        {caret}
      </button>
      <div class="usermenu__pop" role="menu">
        <div class="usermenu__head">{head}</div>
        <a class="menuitem" role="menuitem" href="https://account.w33d.xyz">{user}<span>Account</span></a>
        <a class="menuitem" role="menuitem" href="https://w33d.xyz">{grid}<span>All apps</span></a>
        <a class="menuitem menuitem--danger" role="menuitem" href="{logout}">{logout_icon}<span>Log out</span></a>
      </div>
    </div>
  </div>
</header>"##,
        app = APP_ACCENT,
        app_soft = APP_ACCENT_SOFT,
        model_pill = model_pill,
        sparkles = SPARKLES_SVG,
        chat_nav = nav_item("/", "Chat", "chat", CHAT_ICON_SVG),
        prompts_nav = nav_item("/prompts", "Prompts", "prompts", PROMPTS_ICON_SVG),
        flows_nav = nav_item("/flows", "Flows", "flows", FLOWS_ICON_SVG),
        grid = GRID_ICON_SVG,
        themeswitch = themeswitch(theme),
        langswitch = odyssey::lang_switcher(locale),
        avatar = avatar_html,
        name = name_html,
        caret = CARET_ICON_SVG,
        head = head_html,
        user = USER_ICON_SVG,
        logout = LOGOUT_URL,
        logout_icon = LOGOUT_ICON_SVG,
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
pub fn error_page(status: StatusCode, message: &str, locale: odyssey::Locale) -> String {
    let code = status.as_u16();
    let reason = status.canonical_reason().unwrap_or("Error");
    format!(
        r#"<!DOCTYPE html>
<html lang="{lang}"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<title>{code} {reason} · Familiar</title><link rel="stylesheet" href="/assets/familiar-20260909.css"></head>
<body class="page-v2">
{appbar}
<main class="v2-page" id="main" tabindex="-1">
  <div class="status-wrap">
   <div class="status-tile">
    <div class="status-tile__code">{code}</div>
    <h1 class="status-tile__heading">{reason}</h1>
    <p class="status-tile__detail">{msg}</p>
    <a class="btn btn-primary" href="/">Back to Familiar</a>
   </div>
  </div>
</main>
</body></html>"#,
        appbar = appbar("chat", "—", "light", locale, ""),
        lang = locale.bcp47(),
        code = code,
        reason = esc(reason),
        msg = esc(message),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{header, HeaderValue};

    #[test]
    fn locale_of_prefers_language_cookie_and_defaults_to_english() {
        let mut headers = HeaderMap::new();
        assert_eq!(locale_of(&headers), odyssey::Locale::En);

        headers.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("ja-JP, en;q=0.5"),
        );
        assert_eq!(locale_of(&headers), odyssey::Locale::Ja);

        headers.insert(
            header::COOKIE,
            HeaderValue::from_static("session=x; __Secure-lang=zh"),
        );
        assert_eq!(locale_of(&headers), odyssey::Locale::Zh);
    }

    #[test]
    fn appbar_embeds_language_switcher_next_to_theme_switcher() {
        let html = appbar("chat", "user@example.test", "dark", odyssey::Locale::Zh, "hf-sovereign");

        assert!(html.contains(r#"class="themeswitch""#));
        assert!(html.contains(r#"class="langswitch""#));
        assert!(html.contains(r#"href="/_gw/lang?to=zh" aria-current="true""#));
    }

    #[test]
    fn error_page_uses_locale_bcp47_tag() {
        let html = error_page(
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed",
            odyssey::Locale::Ja,
        );

        assert!(html.contains(r#"<html lang="ja">"#));
        assert!(html.contains(r#"class="langswitch""#));
        assert!(html.contains(r#"href="/assets/familiar-20260909.css""#));
        assert!(!html.contains("<style>"));
    }
}
