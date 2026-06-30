//! The SSO-gated chat surface + the message/Relay flow.
//!
//! `GET /` renders the conversation sidebar, the active thread, and the composer. `POST
//! /api/conversations` opens a new chat; `POST /api/conversations/{id}/messages` stores the user
//! turn, builds the system-prompt + history message array, calls Relay, stores + renders the
//! assistant reply (markdown-sanitized), and emits a non-blocking `familiar.ask` audit event.
//! `GET /api/conversations/{id}` returns the thread as JSON. Every conversation is owned by the
//! gateway-injected subject; a non-owner sees a 404 (no existence leak). Relay being down NEVER
//! 500s — the user sees a graceful "assistant unavailable" note that is also persisted in-thread.

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Form, Json};
use serde::Deserialize;
use serde_json::json;

use crate::audit::AuditEvent;
use crate::auth;
use crate::config::TITLE_MAX_CHARS;
use crate::error::AppError;
use crate::handlers::{esc, fmt_time, topbar, APP_CSS, SHIELD_SVG};
use crate::relay::{self, ChatMessage};
use crate::store::{Conversation, Message};
use crate::{markdown, new_id, now_secs, AppState};

const CHAT_HTML: &str = include_str!("../../templates/chat.html");

/// The graceful note shown (and persisted) when Relay is unreachable / errors. Markdown italic.
const UNAVAILABLE_NOTE: &str = "_Familiar is temporarily unavailable — the model gateway did not \
respond. Your message was saved; please try again._";

/// `GET /` query: `c` selects the active conversation (defaults to the most recent).
#[derive(Debug, Deserialize)]
pub struct IndexQuery {
    #[serde(default)]
    pub c: Option<String>,
}

/// Compose form body: the message content + the double-submit CSRF token.
#[derive(Debug, Deserialize)]
pub struct MessageForm {
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub csrf_token: String,
}

/// New-chat form body: just the CSRF token (identity comes from the gateway headers).
#[derive(Debug, Deserialize)]
pub struct NewChatForm {
    #[serde(default)]
    pub csrf_token: String,
}

// ---------------------------------------------------------------------------
// GET / — the chat UI
// ---------------------------------------------------------------------------

/// `GET /` — sidebar of my conversations + the active thread + the composer.
pub async fn index(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<IndexQuery>,
) -> Result<Response, AppError> {
    let (sub, email) = auth::require_user(&headers)?;
    let (csrf, set_cookie) = auth::ensure_csrf(&headers);

    let convs = state.store.list_conversations(&sub).await;

    // Resolve the active conversation: the requested `c` (own only), else the most recent.
    let active = match q.c.as_deref() {
        Some(id) => state
            .store
            .get_conversation(id)
            .await
            .filter(|c| c.user_sub == sub),
        None => convs.first().cloned(),
    };

    let sidebar = render_sidebar(&convs, active.as_ref().map(|c| c.id.as_str()));

    let main = match &active {
        Some(conv) => {
            let messages = state.store.list_messages(&conv.id).await;
            render_thread(conv, &messages, &csrf)
        }
        None => render_empty(&csrf),
    };

    let page = CHAT_HTML
        .replace("{{CSS}}", APP_CSS)
        .replace("{{TOPBAR}}", &topbar("Assistant", &email))
        .replace("{{NAV}}", &crate::handlers::surface_nav("chat"))
        .replace("{{CSRF}}", &esc(&csrf))
        .replace("{{CONVERSATIONS}}", &sidebar)
        .replace("{{MAIN}}", &main);

    Ok(html_with_cookie(page, set_cookie))
}

// ---------------------------------------------------------------------------
// POST /api/conversations — new chat
// ---------------------------------------------------------------------------

/// `POST /api/conversations` — open a new chat, then bounce to it.
pub async fn create_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<NewChatForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;

    let now = now_secs();
    let conv = Conversation {
        id: new_id("conv"),
        user_sub: sub.clone(),
        title: "New chat".to_string(),
        created_at: now,
        updated_at: now,
    };
    state.store.create_conversation(&conv).await?;
    tracing::info!(conversation = %conv.id, "conversation created");
    state.audit.emit(AuditEvent::info(
        "familiar.new_chat",
        &sub,
        &conv.id,
        "conversation opened",
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/messages — send a message
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/messages` — store the user turn, call Relay, store + render the
/// assistant reply. Never 500s on a Relay failure; persists a graceful note instead.
pub async fn post_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<MessageForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;

    // Ownership: a non-owner (or unknown id) gets a 404 — no existence leak.
    let conv = owned_conversation(&state, &id, &sub).await?;

    let content = form.content.trim().to_string();
    if content.is_empty() {
        return Err(AppError::InvalidRequest("message is required".to_string()));
    }

    // Light per-user rate cap. A trip never touches Relay or the store.
    if !state.rate.allow(&sub) {
        state.audit.emit(AuditEvent::warning(
            "familiar.rate_limited",
            &sub,
            &conv.id,
            "per-user ask bucket empty",
        ));
        return Err(AppError::TooManyRequests(
            "you're sending messages too fast — wait a moment and retry".to_string(),
        ));
    }

    // 1. persist the user turn.
    let now = now_secs();
    state
        .store
        .add_message(&Message {
            id: new_id("msg"),
            conversation_id: conv.id.clone(),
            role: "user".to_string(),
            content: content.clone(),
            created_at: now,
        })
        .await?;

    // 2. build the Relay request: the persona system prompt + this conversation's full history
    //    (which now includes the just-stored user turn).
    let history = state.store.list_messages(&conv.id).await;
    let mut messages = Vec::with_capacity(history.len() + 1);
    messages.push(ChatMessage::new("system", state.config.system_prompt.clone()));
    for m in &history {
        messages.push(ChatMessage::new(m.role.clone(), m.content.clone()));
    }

    // 3. ask Relay. Any failure degrades to the persisted unavailable note — never a 500.
    let (reply, ok) = match relay::complete(&state.http, &state.config, &messages).await {
        Ok(text) => (text, true),
        Err(e) => {
            tracing::warn!(error = %e, conversation = %conv.id, "relay call failed — degrading");
            (UNAVAILABLE_NOTE.to_string(), false)
        }
    };

    // 4. persist the assistant turn.
    let reply_at = now_secs();
    state
        .store
        .add_message(&Message {
            id: new_id("msg"),
            conversation_id: conv.id.clone(),
            role: "assistant".to_string(),
            content: reply,
            created_at: reply_at,
        })
        .await?;

    // 5. keep the conversation fresh + auto-title it from the first user turn.
    let title = if conv.title == "New chat" {
        markdown::derive_title(&content, TITLE_MAX_CHARS)
    } else {
        conv.title.clone()
    };
    state
        .store
        .update_conversation(&conv.id, &title, reply_at)
        .await?;

    // 6. audit (no prompt/reply content rides the event — only length + outcome).
    state.audit.emit(AuditEvent::info(
        "familiar.ask",
        &sub,
        &conv.id,
        &format!("chars={} relay={}", content.chars().count(), if ok { "ok" } else { "unavailable" }),
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// GET /api/conversations/{id} — JSON history
// ---------------------------------------------------------------------------

/// `GET /api/conversations/{id}` — the conversation + its messages as JSON (own only).
pub async fn conversation_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    let conv = owned_conversation(&state, &id, &sub).await?;
    let messages = state.store.list_messages(&conv.id).await;

    let body = json!({
        "id": conv.id,
        "title": conv.title,
        "created_at": conv.created_at,
        "updated_at": conv.updated_at,
        "messages": messages.iter().map(|m| json!({
            "id": m.id,
            "role": m.role,
            "content": m.content,
            "created_at": m.created_at,
        })).collect::<Vec<_>>(),
    });
    Ok(Json(body).into_response())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Fetch a conversation that `sub` owns, or a `NotFound` (covering both unknown ids and non-owners
/// so existence never leaks across users).
async fn owned_conversation(
    state: &AppState,
    id: &str,
    sub: &str,
) -> Result<Conversation, AppError> {
    state
        .store
        .get_conversation(id)
        .await
        .filter(|c| c.user_sub == sub)
        .ok_or_else(|| AppError::NotFound("no such conversation".to_string()))
}

/// Render the conversation sidebar list. Each row links to `/?c={id}`; the active one is marked.
fn render_sidebar(convs: &[Conversation], active_id: Option<&str>) -> String {
    if convs.is_empty() {
        return r#"<p class="conv-list__empty">No conversations yet.</p>"#.to_string();
    }
    let mut out = String::new();
    for c in convs {
        let is_active = active_id == Some(c.id.as_str());
        out.push_str(&format!(
            r#"<a class="conv-item{active}" href="/?c={id}">
  <span class="conv-item__title">{title}</span>
  <span class="conv-item__time">{time}</span>
</a>"#,
            active = if is_active { " conv-item--active" } else { "" },
            id = esc(&c.id),
            title = esc(&c.title),
            time = esc(&fmt_time(c.updated_at)),
        ));
    }
    out
}

/// Render the active thread (head + bubbles + composer).
fn render_thread(conv: &Conversation, messages: &[Message], csrf: &str) -> String {
    let bubbles = if messages.is_empty() {
        r#"<div class="thread__hint">Send a message to start the conversation.</div>"#.to_string()
    } else {
        messages.iter().map(render_bubble).collect::<String>()
    };

    format!(
        r#"<div class="thread">
  <div class="thread__head">
    <h1 class="thread__title">{title}</h1>
    <span class="thread__count">{count} message{plural}</span>
  </div>
  <div class="messages">
{bubbles}
  </div>
  <form class="composer" method="post" action="/api/conversations/{id}/messages">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <textarea class="composer__input" name="content" rows="3" maxlength="8000" required placeholder="Ask Familiar about the estate&hellip;"></textarea>
    <div class="composer__actions">
      <span class="composer__hint">Familiar answers over the sovereign model gateway.</span>
      <button class="btn btn-primary" type="submit">Send</button>
    </div>
  </form>
</div>"#,
        title = esc(&conv.title),
        count = messages.len(),
        plural = if messages.len() == 1 { "" } else { "s" },
        bubbles = bubbles,
        id = esc(&conv.id),
        csrf = esc(csrf),
    )
}

/// Render one message bubble. User content is escaped text (whitespace preserved via CSS); the
/// assistant reply is sanitized markdown.
fn render_bubble(m: &Message) -> String {
    let (role_class, role_label, body) = if m.role == "assistant" {
        ("assistant", "Familiar", markdown::render_html(&m.content))
    } else if m.role == "system" {
        ("system", "System", format!("<p>{}</p>", esc(&m.content)))
    } else {
        ("user", "You", format!("<p>{}</p>", esc(&m.content)))
    };
    format!(
        r#"<div class="msg msg--{cls}">
  <div class="msg__meta"><span class="msg__role">{label}</span><span class="msg__time">{time}</span></div>
  <div class="msg__body markdown">{body}</div>
</div>"#,
        cls = role_class,
        label = role_label,
        time = esc(&fmt_time(m.created_at)),
        body = body,
    )
}

/// Render the empty state (no conversation selected/exists) with a New-chat call to action.
fn render_empty(csrf: &str) -> String {
    format!(
        r#"<div class="empty-chat">
  <div class="empty-chat__glyph" aria-hidden="true">{shield}</div>
  <h1 class="empty-chat__title">Familiar</h1>
  <p class="empty-chat__sub">Your HOLDFAST operator assistant. Open a new chat to begin.</p>
  <form method="post" action="/api/conversations">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <button class="btn btn-primary" type="submit">Start a new chat</button>
  </form>
</div>"#,
        shield = SHIELD_SVG,
        csrf = esc(csrf),
    )
}

/// A 303 redirect (post/redirect/get).
fn redirect(location: &str) -> Response {
    (
        StatusCode::SEE_OTHER,
        [(
            header::LOCATION,
            HeaderValue::from_str(location).expect("valid location"),
        )],
    )
        .into_response()
}

/// An HTML response, optionally attaching a freshly-minted CSRF `Set-Cookie`.
fn html_with_cookie(body: String, set_cookie: Option<String>) -> Response {
    let mut resp = Html(body).into_response();
    if let Some(c) = set_cookie {
        if let Ok(value) = HeaderValue::from_str(&c) {
            resp.headers_mut().insert(header::SET_COOKIE, value);
        }
    }
    resp
}
