//! The SSO-gated chat surface + the message/Relay flow.
//!
//! `GET /` renders the conversation sidebar, the active thread, and the composer. `POST
//! /api/conversations` opens a new chat; `POST /api/conversations/{id}/messages` stores the user
//! turn, builds the system-prompt + history message array, calls Relay, stores + renders the
//! assistant reply (markdown-sanitized), and emits a non-blocking `familiar.ask` audit event.
//! `GET /api/conversations/{id}` returns the thread as JSON. Every conversation is owned by the
//! gateway-injected subject; a non-owner sees a 404 (no existence leak). Relay being down NEVER
//! 500s — the user sees a graceful "assistant unavailable" note that is also persisted in-thread.

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::{Form, Json};
use serde::Deserialize;
use serde_json::json;
use tokio_stream::wrappers::ReceiverStream;

use crate::actions::{self, SiblingLinks};
use crate::audit::AuditEvent;
use crate::auth;
use crate::config::{
    persona_preset, KNOWLEDGE_MAX_CHARS, PERSONA_PRESETS, PROMPT_BODY_MAX_CHARS,
    PROMPT_TITLE_MAX_CHARS, SYSTEM_PROMPT_MAX_CHARS, TITLE_MAX_CHARS, TITLE_MAX_WORDS,
};
use crate::error::AppError;
use crate::handlers::{app_css, appbar, esc, fmt_time, locale_of, theme_of, SHIELD_SVG};
use crate::relay::{self, ChatMessage};
use crate::store::{
    Conversation, ConversationShare, Message, PromptTemplate, ProposedAction, ACTION_PROPOSED,
};
use crate::{markdown, new_id, now_secs, AppState};

const CHAT_HTML: &str = include_str!("../../templates/chat.html");
const PROMPTS_HTML: &str = include_str!("../../templates/prompts.html");
const SHARE_HTML: &str = include_str!("../../templates/share.html");

/// Progressive-enhancement client that streams the assistant reply over SSE and degrades to the
/// native one-shot POST. Inlined into the page (no separate static route), mirroring `app_css()`.
const CHAT_JS: &str = include_str!("../../static/chat.js");

/// The graceful note shown (and persisted) when Relay is unreachable / errors. Markdown italic.
const UNAVAILABLE_NOTE: &str = "_Familiar is temporarily unavailable — the model gateway did not \
respond. Your message was saved; please try again._";

/// Per-chunk pacing for the SSE token stream — small enough to feel live, not so small it floods.
const STREAM_CHUNK_DELAY: Duration = Duration::from_millis(15);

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

/// A form carrying only the CSRF token (delete / regenerate — the target is the path id).
#[derive(Debug, Deserialize)]
pub struct CsrfForm {
    #[serde(default)]
    pub csrf_token: String,
}

/// Rename form body: the new title + the double-submit CSRF token.
#[derive(Debug, Deserialize)]
pub struct RenameForm {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub csrf_token: String,
}

/// Customize form body: an optional free-text persona `system_prompt`, or a `preset` id to apply a
/// preset persona (the preset's text is resolved server-side), plus the CSRF token. An empty
/// `system_prompt` with no `preset` clears the persona back to the default behavior.
#[derive(Debug, Deserialize)]
pub struct CustomizeForm {
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub csrf_token: String,
}

/// Knowledge form body: optional reference text + CSRF. Empty clears the block.
#[derive(Debug, Deserialize)]
pub struct KnowledgeForm {
    #[serde(default)]
    pub knowledge: String,
    #[serde(default)]
    pub csrf_token: String,
}

/// Prompt-library form body: title + body + CSRF.
#[derive(Debug, Deserialize)]
pub struct PromptForm {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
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

    let prompts = state.store.list_prompts(&sub).await;
    let now = now_secs();
    let sidebar = render_sidebar(&convs, active.as_ref().map(|c| c.id.as_str()), now);

    let main = match &active {
        Some(conv) => {
            let messages = state.store.list_messages(&conv.id).await;
            let actions = state.store.list_actions(&conv.id).await;
            let shares = state.store.list_conversation_shares(&conv.id).await;
            render_thread(conv, &messages, &actions, &shares, &prompts, &csrf)
        }
        None => render_empty(&csrf),
    };

    let locale = locale_of(&headers);
    let theme = theme_of(&headers);
    let page = CHAT_HTML
        .replace("{{CSS}}", app_css())
        .replace("{{LANG}}", locale.bcp47())
        .replace("{{THEME}}", odyssey::html_theme_attr(theme))
        .replace("{{COLOR_SCHEME}}", odyssey::color_scheme_meta(theme))
        .replace("{{TOPBAR}}", &appbar("chat", &email, theme, locale))
        .replace("{{CSRF}}", &esc(&csrf))
        .replace("{{CONVERSATIONS}}", &sidebar)
        .replace("{{MAIN}}", &main)
        .replace("{{SCRIPT}}", CHAT_JS);

    Ok(html_with_cookie(page, set_cookie))
}

// ---------------------------------------------------------------------------
// GET /prompts + POST /api/prompts* — saved prompt library
// ---------------------------------------------------------------------------

/// `GET /prompts` — manage the signed-in user's saved reusable prompt templates.
pub async fn prompts_page(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let (sub, email) = auth::require_user(&headers)?;
    let (csrf, set_cookie) = auth::ensure_csrf(&headers);
    let prompts = state.store.list_prompts(&sub).await;
    let locale = locale_of(&headers);
    let theme = theme_of(&headers);
    let page = PROMPTS_HTML
        .replace("{{CSS}}", app_css())
        .replace("{{LANG}}", locale.bcp47())
        .replace("{{THEME}}", odyssey::html_theme_attr(theme))
        .replace("{{COLOR_SCHEME}}", odyssey::color_scheme_meta(theme))
        .replace("{{TOPBAR}}", &appbar("prompts", &email, theme, locale))
        .replace("{{CSRF}}", &esc(&csrf))
        .replace("{{TITLE_MAX}}", &PROMPT_TITLE_MAX_CHARS.to_string())
        .replace("{{BODY_MAX}}", &PROMPT_BODY_MAX_CHARS.to_string())
        .replace("{{COUNT}}", &prompts.len().to_string())
        .replace("{{PROMPTS}}", &render_prompts(&prompts, &csrf))
        .replace("{{SCRIPT}}", CHAT_JS);
    Ok(html_with_cookie(page, set_cookie))
}

/// `POST /api/prompts` — create a prompt template owned by the signed-in subject.
pub async fn create_prompt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<PromptForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let (title, body) = normalize_prompt_form(&form)?;
    let prompt = PromptTemplate {
        id: new_id("prompt"),
        owner_sub: sub.clone(),
        title,
        body,
        created_at: now_secs(),
    };
    state.store.create_prompt(&prompt).await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.prompt_create",
        &sub,
        &prompt.id,
        "prompt created",
    ));
    Ok(redirect("/prompts"))
}

/// `POST /api/prompts/{id}` — update one owned prompt template.
pub async fn update_prompt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<PromptForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let prompt = owned_prompt(&state, &id, &sub).await?;
    let (title, body) = normalize_prompt_form(&form)?;
    state.store.update_prompt(&prompt.id, &title, &body).await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.prompt_update",
        &sub,
        &prompt.id,
        "prompt updated",
    ));
    Ok(redirect("/prompts"))
}

/// `POST /api/prompts/{id}/delete` — delete one owned prompt template.
pub async fn delete_prompt(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let prompt = owned_prompt(&state, &id, &sub).await?;
    state.store.delete_prompt(&prompt.id).await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.prompt_delete",
        &sub,
        &prompt.id,
        "prompt deleted",
    ));
    Ok(redirect("/prompts"))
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
        pinned: false,
        system_prompt: String::new(),
        knowledge: String::new(),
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

    // 1b. deterministic intent routing: an action message ("draft a blog post", "schedule …",
    //     "draft a reply …", or a /blog|/schedule|/mail slash-command) is PROPOSED, not chatted.
    //     We draft the content, build a prefilled sibling deep link, persist the proposal, and
    //     narrate it — the user confirms + commits in the real app through the gateway.
    if let Some(intent) = actions::route_intent(&content) {
        let (reply_at, _narration) = propose_action(&state, &sub, &conv, &intent).await?;
        let title = fresh_title(&conv, &content);
        state
            .store
            .update_conversation(&conv.id, &title, reply_at)
            .await?;
        return Ok(redirect(&format!("/?c={}", conv.id)));
    }

    // 2-4. ask Relay over the full history (incl. the just-stored user turn) and persist the
    //       assistant turn. Any Relay failure degrades to the persisted note — never a 500.
    let (ok, reply_at, _reply) = generate_reply(&state, &conv.id).await?;

    // 5. keep the conversation fresh + auto-title it from the first user turn.
    let title = fresh_title(&conv, &content);
    state
        .store
        .update_conversation(&conv.id, &title, reply_at)
        .await?;

    // 6. audit (no prompt/reply content rides the event — only length + outcome).
    state.audit.emit(AuditEvent::info(
        "familiar.ask",
        &sub,
        &conv.id,
        &format!(
            "chars={} relay={}",
            content.chars().count(),
            if ok { "ok" } else { "unavailable" }
        ),
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/stream — send a message, stream the reply (SSE)
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/stream` — the progressive-enhancement twin of [`post_message`]:
/// same guards (SSO, double-submit CSRF, owner-scope 404, rate cap, intent routing) and the SAME
/// persistence (the user turn and the assistant turn are stored EXACTLY as the one-shot path), but
/// the response is a `text/event-stream` that replays the assistant reply to the browser
/// token-by-token. The chat UI JS consumes it; a non-JS client (or any pre-commit failure) falls
/// back to [`post_message`].
///
/// STREAMING NOTE: two producers back the SAME browser wire contract (`data: {"t":"…"}` token
/// events terminated by `data: {"done":true,"c":"…"}`), chosen per request:
///
/// - NATIVE (an upstream Relay is reachable): [`relay::open_stream`] sends `stream:true` and Relay
///   answers an unbuffered `text/event-stream` of OpenAI `chat.completion.chunk` deltas.
///   [`native_stream_response`] parses each `delta.content`, forwards it to the browser AS IT
///   ARRIVES, accumulates the full text server-side, and persists the assembled assistant turn when
///   the stream completes (mid-stream upstream error → persist what accumulated + a clear note).
/// - FALLBACK (no upstream / a pre-stream Relay failure): the reply is computed AND persisted in
///   full by the one-shot [`generate_reply`] BEFORE streaming, then [`sse_response`] re-chunks that
///   final text — byte-identical to the pre-native behavior (an interrupted stream loses nothing
///   because persistence already happened).
///
/// The user turn is persisted up-front on BOTH producers, so a pre-commit guard failure (4xx) never
/// writes anything and the non-JS client safely retries via [`post_message`].
pub async fn stream_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<MessageForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;

    // Ownership: a non-owner (or unknown id) gets a 404 — no existence leak (mirrors post_message).
    let conv = owned_conversation(&state, &id, &sub).await?;

    let content = form.content.trim().to_string();
    if content.is_empty() {
        return Err(AppError::InvalidRequest("message is required".to_string()));
    }

    // Same light per-user rate cap as the one-shot send path (both hit Relay).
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

    // 1. persist the user turn (identical to post_message).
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

    // 1b. deterministic intent routing: an action message is PROPOSED, not chatted. We persist the
    //     proposal + narration exactly as the one-shot path, then STREAM the narration; on `done`
    //     the client reloads and the interactive confirm card renders server-side.
    if let Some(intent) = actions::route_intent(&content) {
        let (reply_at, narration) = propose_action(&state, &sub, &conv, &intent).await?;
        let title = fresh_title(&conv, &content);
        state
            .store
            .update_conversation(&conv.id, &title, reply_at)
            .await?;
        return Ok(sse_response(narration, conv.id));
    }

    let title = fresh_title(&conv, &content);
    let content_chars = content.chars().count();

    // 2. NATIVE first: open Relay's token stream over the full history (persona + the just-stored
    //    user turn). If Relay accepts `stream:true` (2xx), proxy the deltas live and persist the
    //    assembled reply when the stream ends — the store write + audit happen in that producer.
    let messages = build_messages(&state, &conv.id).await;
    match relay::open_stream(&state.http, &state.config, &messages).await {
        Ok(upstream) => Ok(native_stream_response(
            state.clone(),
            upstream,
            conv.id,
            title,
            sub,
            content_chars,
        )),
        // 3. FALLBACK: no upstream / a pre-stream Relay failure. Compute + persist the reply in full
        //    (degrades to the note — never a 500), refresh the conversation, then re-chunk it. This
        //    arm is byte-identical to the pre-native streaming path.
        Err(e) => {
            tracing::warn!(error = %e, conversation = %conv.id, "relay stream unavailable — one-shot fallback");
            let (ok, reply_at, reply) = generate_reply(&state, &conv.id).await?;
            state
                .store
                .update_conversation(&conv.id, &title, reply_at)
                .await?;
            state.audit.emit(AuditEvent::info(
                "familiar.ask",
                &sub,
                &conv.id,
                &format!(
                    "chars={content_chars} relay={} mode=stream transport=fallback",
                    if ok { "ok" } else { "unavailable" }
                ),
            ));
            Ok(sse_response(reply, conv.id))
        }
    }
}

/// Suffix appended to a partially-streamed reply when Relay's connection drops MID-STREAM, so the
/// persisted history makes the interruption explicit (rendered through the same markdown sanitizer
/// as any assistant turn on the reload). Markdown italic.
const STREAM_INTERRUPTED_NOTE: &str = "\n\n_[Reply interrupted — the model gateway connection \
dropped mid-stream. The partial reply above was saved.]_";

/// Stream Relay's NATIVE token deltas to the browser and persist the assembled reply when done.
///
/// A spawned producer reads Relay's unbuffered `chat.completion.chunk` SSE body, pulls each
/// `delta.content` (see [`relay::parse_delta`]), and forwards it as one `data: {"t":"…"}` event —
/// the SAME framing [`sse_response`] uses, so `chat.js` needs no change. Every fragment is also
/// accumulated server-side; when the stream ends the assembled reply is persisted as the assistant
/// turn and the conversation is refreshed EXACTLY like the one-shot path (history is never lost).
///
/// Failure handling:
/// - a MID-STREAM upstream error persists whatever accumulated plus [`STREAM_INTERRUPTED_NOTE`]
///   (or the graceful unavailable note if nothing arrived) and marks the audit `relay=error`;
/// - a stream that completes with NO content mirrors the one-shot empty-reply degrade (the note);
/// - a BROWSER disconnect (the token channel closes) stops forwarding but keeps draining Relay so
///   the full reply is still persisted — nothing is lost.
///
/// The terminal `data: {"done":true,"c":"…"}` event is sent AFTER persistence, so `chat.js`'s
/// reload always observes the committed, server-sanitized thread.
fn native_stream_response(
    state: AppState,
    upstream: reqwest::Response,
    conv_id: String,
    title: String,
    sub: String,
    content_chars: usize,
) -> Response {
    use axum::body::Bytes;
    use tokio_stream::StreamExt;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::convert::Infallible>>(32);
    tokio::spawn(async move {
        let mut stream = Box::pin(upstream.bytes_stream());
        let mut buf: Vec<u8> = Vec::new();
        let mut assembled = String::new();
        let mut browser_alive = true;
        let mut interrupted = false;

        'outer: while let Some(item) = stream.next().await {
            let bytes = match item {
                Ok(b) => b,
                // Mid-stream transport failure: stop, then persist what we already have below.
                Err(_) => {
                    interrupted = true;
                    break;
                }
            };
            buf.extend_from_slice(&bytes);
            // An SSE `data:` payload is a single line; process every COMPLETE line and keep any
            // trailing partial in `buf`. Decoding a whole line is UTF-8 safe even if a chunk split a
            // multibyte token across a network boundary.
            while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                let line = line.trim();
                let Some(payload) = line.strip_prefix("data:") else {
                    continue;
                };
                let payload = payload.trim();
                if payload == "[DONE]" {
                    break 'outer;
                }
                let Some(delta) = relay::parse_delta(payload) else {
                    continue;
                };
                if delta.is_empty() {
                    continue;
                }
                assembled.push_str(&delta);
                if browser_alive {
                    let frame = format!("data: {}\n\n", json!({ "t": delta }));
                    if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                        // Browser gone: keep draining Relay so history is still persisted below.
                        browser_alive = false;
                    }
                }
            }
        }

        // Persist the assistant turn EXACTLY like the one-shot path so history is never lost.
        let assembled = assembled.trim();
        let (final_text, ok) = if interrupted {
            if assembled.is_empty() {
                (UNAVAILABLE_NOTE.to_string(), false)
            } else {
                (format!("{assembled}{STREAM_INTERRUPTED_NOTE}"), false)
            }
        } else if assembled.is_empty() {
            // The stream completed but produced no content — mirror the one-shot empty-reply degrade.
            (UNAVAILABLE_NOTE.to_string(), false)
        } else {
            (assembled.to_string(), true)
        };

        let reply_at = now_secs();
        if let Err(e) = state
            .store
            .add_message(&Message {
                id: new_id("msg"),
                conversation_id: conv_id.clone(),
                role: "assistant".to_string(),
                content: final_text,
                created_at: reply_at,
            })
            .await
        {
            tracing::error!(error = %e, conversation = %conv_id, "stream reply persist failed");
        }
        if let Err(e) = state
            .store
            .update_conversation(&conv_id, &title, reply_at)
            .await
        {
            tracing::error!(error = %e, conversation = %conv_id, "stream conversation update failed");
        }

        state.audit.emit(AuditEvent::info(
            "familiar.ask",
            &sub,
            &conv_id,
            &format!(
                "chars={content_chars} relay={} mode=stream transport=native",
                if ok { "ok" } else { "error" }
            ),
        ));

        // Reload the canonical, server-sanitized thread (persisted before this event is sent).
        if browser_alive {
            let done = format!("data: {}\n\n", json!({ "done": true, "c": conv_id }));
            let _ = tx.send(Ok(Bytes::from(done))).await;
        }
    });

    sse_body_response(rx)
}

/// Split the final reply into word-sized chunks for the token stream. `split_inclusive` keeps each
/// trailing space, so concatenating every emitted chunk reproduces `reply` byte-for-byte on the
/// client (before it reloads to the server-sanitized markdown render).
fn chunk_reply(reply: &str) -> Vec<String> {
    reply.split_inclusive(' ').map(str::to_string).collect()
}

/// Build the `text/event-stream` response that replays `reply` as a sequence of
/// `data: {"t":"<chunk>"}` token events, terminated by a `data: {"done":true,"c":"<id>"}` event
/// telling the client to reload the canonical thread (`/?c={id}`). Payloads are JSON so embedded
/// newlines/quotes in the reply survive the SSE framing intact.
///
/// The reply is ALREADY persisted before this runs, so a mid-stream client disconnect drops the
/// producer task (the `send` errors) and loses NOTHING from history.
fn sse_response(reply: String, conv_id: String) -> Response {
    use axum::body::Bytes;

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::convert::Infallible>>(32);
    tokio::spawn(async move {
        for chunk in chunk_reply(&reply) {
            let frame = format!("data: {}\n\n", json!({ "t": chunk }));
            if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                return; // client gone — persistence already happened, nothing to unwind
            }
            tokio::time::sleep(STREAM_CHUNK_DELAY).await;
        }
        let done = format!("data: {}\n\n", json!({ "done": true, "c": conv_id }));
        let _ = tx.send(Ok(Bytes::from(done))).await;
    });

    sse_body_response(rx)
}

/// Wrap a token-event receiver in the shared `text/event-stream` response (content type, no-cache,
/// and `x-accel-buffering: no` to defeat proxy response buffering so events reach the browser as
/// they are produced). Both the re-chunk [`sse_response`] and the native [`native_stream_response`]
/// producers feed this, so the browser wire framing is identical regardless of the source.
fn sse_body_response(
    rx: tokio::sync::mpsc::Receiver<Result<axum::body::Bytes, std::convert::Infallible>>,
) -> Response {
    use axum::body::Body;

    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

/// Auto-title a still-default conversation from its first user turn (first ~6 words); otherwise keep
/// the title.
fn fresh_title(conv: &Conversation, first_content: &str) -> String {
    if conv.title == "New chat" {
        markdown::derive_auto_title(first_content, TITLE_MAX_WORDS, TITLE_MAX_CHARS)
    } else {
        conv.title.clone()
    }
}

/// The sibling compose bases from config, for [`actions::deep_link`].
fn sibling_links(state: &AppState) -> SiblingLinks<'_> {
    SiblingLinks {
        blog: &state.config.blog_base_url,
        cal: &state.config.cal_base_url,
        mail: &state.config.mail_base_url,
    }
}

/// Draft an action, persist it as a `proposed` row on the conversation, and add a short assistant
/// narration turn. Returns the narration's `created_at` (used to refresh `updated_at`). The body is
/// drafted by Relay when reachable; a Relay failure degrades to the deterministic fallback body
/// (NEVER a 500). Familiar NEVER POSTs to a sibling — only the deep link is built + stored.
async fn propose_action(
    state: &AppState,
    sub: &str,
    conv: &Conversation,
    intent: &actions::Intent,
) -> Result<(i64, String), AppError> {
    // Draft the body via Relay (single-shot); degrade to the deterministic fallback on failure.
    let model_text =
        relay::complete_prompt(&state.http, &state.config, &actions::draft_prompt(intent))
            .await
            .ok();
    let draft = actions::build_draft(intent, model_text.as_deref());
    let link = actions::deep_link(&sibling_links(state), &draft);

    let extra = match draft.kind {
        actions::ActionKind::Schedule => draft.when.clone(),
        actions::ActionKind::Mail => draft.recipient.clone(),
        actions::ActionKind::Blog => String::new(),
    };

    let now = now_secs();
    state
        .store
        .add_action(&ProposedAction {
            id: new_id("act"),
            conversation_id: conv.id.clone(),
            kind: draft.kind.as_str().to_string(),
            title: draft.title.clone(),
            body: draft.body.clone(),
            extra,
            deep_link: link,
            status: ACTION_PROPOSED.to_string(),
            created_at: now,
        })
        .await?;

    // A concise assistant narration turn so the thread reads naturally (the interactive confirm
    // card is rendered separately from the persisted proposal).
    let narration = format!(
        "I drafted a {label} titled **{title}**. Review it below, then confirm to open it \
         prefilled in {app} — you commit there.",
        label = draft.kind.label(),
        title = draft.title,
        app = draft.kind.app_name(),
    );
    let reply_at = now_secs();
    state
        .store
        .add_message(&Message {
            id: new_id("msg"),
            conversation_id: conv.id.clone(),
            role: "assistant".to_string(),
            content: narration.clone(),
            created_at: reply_at,
        })
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.action_proposed",
        sub,
        &conv.id,
        &format!("kind={}", draft.kind.as_str()),
    ));

    Ok((reply_at, narration))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/regenerate — redo the last assistant reply
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/regenerate` — drop the trailing assistant turn and re-ask Relay
/// over the remaining history (ending at the last user turn). Owner-scoped, CSRF-guarded, rate-
/// capped (it hits Relay). Never 500s on a Relay failure; persists the graceful note instead.
pub async fn regenerate_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    // Regenerate calls Relay, so it draws from the same per-user bucket as a normal ask.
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

    // Drop the trailing assistant turn so Relay re-answers the last user turn. If the thread does
    // not end in an assistant reply there is nothing to regenerate.
    let history = state.store.list_messages(&conv.id).await;
    match history.last() {
        Some(last) if last.role == "assistant" => {
            state.store.delete_message(&last.id).await?;
        }
        _ => {
            return Err(AppError::InvalidRequest(
                "nothing to regenerate".to_string(),
            ))
        }
    }

    let (ok, reply_at, _reply) = generate_reply(&state, &conv.id).await?;
    state
        .store
        .update_conversation(&conv.id, &conv.title, reply_at)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.regenerate",
        &sub,
        &conv.id,
        &format!("relay={}", if ok { "ok" } else { "unavailable" }),
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/messages/{mid}/edit — truncate from an edited user turn
// ---------------------------------------------------------------------------

async fn truncate_from_user_turn(
    state: &AppState,
    conv_id: &str,
    mid: &str,
    content: &str,
) -> Result<(), AppError> {
    let history = state.store.list_messages(conv_id).await;
    let Some(pos) = history.iter().position(|m| m.id == mid) else {
        return Err(AppError::NotFound("no such message".to_string()));
    };
    if history[pos].role != "user" {
        return Err(AppError::InvalidRequest(
            "only your own messages can be edited".to_string(),
        ));
    }

    for m in &history[pos..] {
        state.store.delete_message(&m.id).await?;
    }

    state
        .store
        .add_message(&Message {
            id: new_id("msg"),
            conversation_id: conv_id.to_string(),
            role: "user".to_string(),
            content: content.to_string(),
            created_at: now_secs(),
        })
        .await?;
    Ok(())
}

/// `POST /api/conversations/{id}/messages/{mid}/edit` — replace an earlier user turn, drop
/// everything after it, then re-ask Relay over the rebuilt history.
pub async fn edit_message(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, mid)): Path<(String, String)>,
    Form(form): Form<MessageForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let content = form.content.trim().to_string();
    if content.is_empty() {
        return Err(AppError::InvalidRequest("message is required".to_string()));
    }

    // Regenerate calls Relay, so it draws from the same per-user bucket as a normal ask.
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

    truncate_from_user_turn(&state, &conv.id, &mid, &content).await?;
    let (ok, reply_at, _reply) = generate_reply(&state, &conv.id).await?;
    state
        .store
        .update_conversation(&conv.id, &conv.title, reply_at)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.edit",
        &sub,
        &conv.id,
        &format!("relay={}", if ok { "ok" } else { "unavailable" }),
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

/// `POST /api/conversations/{id}/messages/{mid}/edit/stream` — streaming twin of
/// [`edit_message`], with the same truncate-and-rebuild semantics.
pub async fn edit_message_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, mid)): Path<(String, String)>,
    Form(form): Form<MessageForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let content = form.content.trim().to_string();
    if content.is_empty() {
        return Err(AppError::InvalidRequest("message is required".to_string()));
    }

    // Regenerate calls Relay, so it draws from the same per-user bucket as a normal ask.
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

    let content_chars = content.chars().count();
    truncate_from_user_turn(&state, &conv.id, &mid, &content).await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.edit",
        &sub,
        &conv.id,
        "mode=stream",
    ));

    let messages = build_messages(&state, &conv.id).await;
    match relay::open_stream(&state.http, &state.config, &messages).await {
        Ok(upstream) => Ok(native_stream_response(
            state.clone(),
            upstream,
            conv.id,
            conv.title.clone(),
            sub,
            content_chars,
        )),
        Err(e) => {
            tracing::warn!(error = %e, conversation = %conv.id, "relay stream unavailable — edit one-shot fallback");
            let (ok, reply_at, reply) = generate_reply(&state, &conv.id).await?;
            state
                .store
                .update_conversation(&conv.id, &conv.title, reply_at)
                .await?;
            state.audit.emit(AuditEvent::info(
                "familiar.ask",
                &sub,
                &conv.id,
                &format!(
                    "relay={} mode=stream transport=fallback",
                    if ok { "ok" } else { "unavailable" }
                ),
            ));
            Ok(sse_response(reply, conv.id))
        }
    }
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/rename — rename a conversation
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/rename` — set a new title (owner-scoped, CSRF-guarded). Reuses the
/// `update_conversation` store method; `updated_at` is preserved so the sidebar order is unchanged.
pub async fn rename_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<RenameForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let raw = form.title.trim();
    if raw.is_empty() {
        return Err(AppError::InvalidRequest("title is required".to_string()));
    }
    // Collapse whitespace + cap length exactly like the auto-title path.
    let title = markdown::derive_title(raw, TITLE_MAX_CHARS);

    state
        .store
        .update_conversation(&conv.id, &title, conv.updated_at)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.rename",
        &sub,
        &conv.id,
        "conversation renamed",
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/pin — pin/unpin a conversation
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/pin` — toggle a conversation's pinned flag (owner-scoped, CSRF-
/// guarded). Pinned conversations float to the top of the sidebar. `updated_at` is preserved so the
/// recency order within each group is unchanged.
pub async fn pin_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let pinned = !conv.pinned;
    state
        .store
        .set_conversation_pinned(&conv.id, pinned)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.pin",
        &sub,
        &conv.id,
        if pinned { "pinned" } else { "unpinned" },
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/customize — set the per-conversation persona
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/customize` — set (or clear) a conversation's system prompt / persona
/// (owner-scoped, CSRF-guarded). A `preset` id applies a preset persona (resolved server-side);
/// otherwise the free-text `system_prompt` is used, trimmed and length-capped. An empty value clears
/// the persona back to the default (global-persona-only) behavior. `updated_at` is preserved.
pub async fn customize_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CustomizeForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    // A known preset id wins over the free-text field; an unknown preset id is rejected (the client
    // only ever posts ids we render).
    let persona = if !form.preset.is_empty() {
        persona_preset(&form.preset)
            .ok_or_else(|| AppError::InvalidRequest("unknown persona preset".to_string()))?
            .to_string()
    } else {
        // Cap length (chars) so a persona can't bloat every Relay request unboundedly.
        form.system_prompt
            .trim()
            .chars()
            .take(SYSTEM_PROMPT_MAX_CHARS)
            .collect::<String>()
    };

    state
        .store
        .set_conversation_system_prompt(&conv.id, &persona)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.customize",
        &sub,
        &conv.id,
        &format!("persona_chars={}", persona.chars().count()),
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/knowledge — set lightweight reference context
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/knowledge` — set (or clear) a conversation's lightweight reference
/// block. Owner-scoped, CSRF-guarded, length-capped, and injected into Relay as an extra system
/// message after the persona and before history.
pub async fn update_conversation_knowledge(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<KnowledgeForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let knowledge = form
        .knowledge
        .trim()
        .chars()
        .take(KNOWLEDGE_MAX_CHARS)
        .collect::<String>();
    state
        .store
        .set_conversation_knowledge(&conv.id, &knowledge)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.knowledge",
        &sub,
        &conv.id,
        &format!("knowledge_chars={}", knowledge.chars().count()),
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/share — public read-only conversation shares
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/share` — create a public read-only share token for one owned
/// conversation. The public route is `GET /share/{token}` and reads the current transcript snapshot.
pub async fn create_conversation_share(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let share = ConversationShare {
        token: new_id("share"),
        conversation_id: conv.id.clone(),
        created_at: now_secs(),
        revoked: false,
    };
    state.store.create_conversation_share(&share).await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.share_create",
        &sub,
        &conv.id,
        "share created",
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

/// `POST /api/conversations/{id}/shares/{token}/revoke` — revoke one owned share token.
pub async fn revoke_conversation_share(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, token)): Path<(String, String)>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;
    let share = state
        .store
        .get_conversation_share(&token)
        .await
        .filter(|s| s.conversation_id == conv.id)
        .ok_or_else(|| AppError::NotFound("no such share".to_string()))?;

    state.store.revoke_conversation_share(&share.token).await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.share_revoke",
        &sub,
        &conv.id,
        "share revoked",
    ));

    Ok(redirect(&format!("/?c={}", conv.id)))
}

/// `GET /share/{token}` — public, no-SSO, read-only HTML snapshot of the current transcript.
pub async fn public_share(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(token): Path<String>,
) -> Result<Response, AppError> {
    let share = state
        .store
        .get_conversation_share(&token)
        .await
        .filter(|s| !s.revoked)
        .ok_or_else(|| AppError::NotFound("no such share".to_string()))?;
    let conv = state
        .store
        .get_conversation(&share.conversation_id)
        .await
        .ok_or_else(|| AppError::NotFound("no such conversation".to_string()))?;
    let messages = state.store.list_messages(&conv.id).await;
    let locale = locale_of(&headers);
    let theme = theme_of(&headers);
    Ok(Html(render_public_share(&conv, &messages, &share, locale, theme)).into_response())
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/delete — delete a conversation
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/delete` — delete a conversation and all its messages (owner-scoped,
/// CSRF-guarded). A non-owner (or unknown id) gets a 404 — no existence leak. Bounces to `/`.
pub async fn delete_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    state.store.delete_conversation(&conv.id).await?;
    tracing::info!(conversation = %conv.id, "conversation deleted");

    state.audit.emit(AuditEvent::notice(
        "familiar.delete_chat",
        &sub,
        &conv.id,
        "conversation deleted",
    ));

    Ok(redirect("/"))
}

// ---------------------------------------------------------------------------
// JSON twins of pin / rename / delete — progressive enhancement
// ---------------------------------------------------------------------------
//
// Each mirrors its form handler above EXACTLY — same SSO + double-submit CSRF + owner-scope 404 +
// audit event + store method — but answers a small JSON envelope instead of a 303 redirect, so the
// chat UI JS can apply an OPTIMISTIC, no-reload update (rolling back + toasting on any non-2xx). The
// original form routes are UNCHANGED, so a no-JS client still works via post/redirect/get.

/// `POST /api/conversations/{id}/pin.json` — JSON twin of [`pin_conversation`].
pub async fn pin_conversation_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let pinned = !conv.pinned;
    state
        .store
        .set_conversation_pinned(&conv.id, pinned)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.pin",
        &sub,
        &conv.id,
        if pinned { "pinned" } else { "unpinned" },
    ));

    Ok(Json(json!({ "ok": true, "pinned": pinned })).into_response())
}

/// `POST /api/conversations/{id}/rename.json` — JSON twin of [`rename_conversation`]. Returns the
/// server-normalized title so the client renders the same collapsed/capped value it would on reload.
pub async fn rename_conversation_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<RenameForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    let raw = form.title.trim();
    if raw.is_empty() {
        return Err(AppError::InvalidRequest("title is required".to_string()));
    }
    let title = markdown::derive_title(raw, TITLE_MAX_CHARS);

    state
        .store
        .update_conversation(&conv.id, &title, conv.updated_at)
        .await?;

    state.audit.emit(AuditEvent::notice(
        "familiar.rename",
        &sub,
        &conv.id,
        "conversation renamed",
    ));

    Ok(Json(json!({ "ok": true, "title": title })).into_response())
}

/// `POST /api/conversations/{id}/delete.json` — JSON twin of [`delete_conversation`].
pub async fn delete_conversation_json(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let conv = owned_conversation(&state, &id, &sub).await?;

    state.store.delete_conversation(&conv.id).await?;
    tracing::info!(conversation = %conv.id, "conversation deleted (json)");

    state.audit.emit(AuditEvent::notice(
        "familiar.delete_chat",
        &sub,
        &conv.id,
        "conversation deleted",
    ));

    Ok(Json(json!({ "ok": true })).into_response())
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/actions/{action_id}/confirm — commit-through-link
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/actions/{action_id}/confirm` — record the user's confirmation of a
/// proposed action (a local, CSRF-guarded, audited write), then 303-redirect to the sibling compose
/// deep link. Familiar NEVER POSTs to the sibling; the user commits in the real app through the
/// gateway. Owner-scoped: a non-owner (or unknown id) gets a 404 — no existence leak.
pub async fn confirm_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, action_id)): Path<(String, String)>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let (conv, action) = owned_action(&state, &id, &action_id, &sub).await?;

    state
        .store
        .set_action_status(&action.id, crate::store::ACTION_CONFIRMED)
        .await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.action_confirmed",
        &sub,
        &conv.id,
        &format!("kind={} action={}", action.kind, action.id),
    ));

    // Bounce the user to the prefilled compose form (through the gateway).
    Ok(redirect(&action.deep_link))
}

// ---------------------------------------------------------------------------
// POST /api/conversations/{id}/actions/{action_id}/dismiss — discard a proposal
// ---------------------------------------------------------------------------

/// `POST /api/conversations/{id}/actions/{action_id}/dismiss` — discard a proposed action
/// (owner-scoped, CSRF-guarded, audited). Bounces back to the thread.
pub async fn dismiss_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, action_id)): Path<(String, String)>,
    Form(form): Form<CsrfForm>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    auth::verify_csrf(&headers, &form.csrf_token)?;
    let (conv, action) = owned_action(&state, &id, &action_id, &sub).await?;

    state
        .store
        .set_action_status(&action.id, crate::store::ACTION_DISMISSED)
        .await?;
    state.audit.emit(AuditEvent::notice(
        "familiar.action_dismissed",
        &sub,
        &conv.id,
        &format!("kind={} action={}", action.kind, action.id),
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
        "pinned": conv.pinned,
        "system_prompt": conv.system_prompt,
        "knowledge": conv.knowledge,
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
// GET /api/conversations/{id}/export — Markdown transcript download
// ---------------------------------------------------------------------------

/// `GET /api/conversations/{id}/export` — the conversation's transcript as a Markdown file download
/// (own only; a non-owner/unknown id gets a 404 — no existence leak). Served as an INERT attachment:
/// `text/markdown` + `Content-Disposition: attachment` + `X-Content-Type-Options: nosniff`, so a
/// browser downloads the file and NEVER renders/executes any HTML a message might contain.
pub async fn export_conversation(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, AppError> {
    let (sub, _email) = auth::require_user(&headers)?;
    let conv = owned_conversation(&state, &id, &sub).await?;
    let messages = state.store.list_messages(&conv.id).await;

    let body = render_transcript_markdown(&conv, &messages);
    let filename = export_filename(&conv.id);

    let mut resp = (StatusCode::OK, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/markdown; charset=utf-8"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
            .unwrap_or_else(|_| HeaderValue::from_static("attachment")),
    );
    // Defense in depth: never let a sniffing browser treat the download as HTML.
    h.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    Ok(resp)
}

/// Build the plain-text Markdown transcript of a conversation: a title heading, an export subheading,
/// then one `##`-headed section per message (You / Familiar / System) with its stamped body. Message
/// content is emitted verbatim (it IS Markdown); the response headers keep it inert (see
/// [`export_conversation`]). Pure so it is unit-testable.
fn render_transcript_markdown(conv: &Conversation, messages: &[Message]) -> String {
    let mut out = String::new();
    out.push_str(&format!("# {}\n\n", conv.title));
    out.push_str(&format!(
        "_Exported from Familiar · {} message{}_\n",
        messages.len(),
        if messages.len() == 1 { "" } else { "s" },
    ));
    if !conv.system_prompt.trim().is_empty() {
        out.push_str(&format!("\n> **Persona:** {}\n", conv.system_prompt.trim()));
    }
    if !conv.knowledge.trim().is_empty() {
        out.push_str(&format!(
            "\n> **Knowledge:** {} chars attached\n",
            conv.knowledge.trim().chars().count()
        ));
    }
    for m in messages {
        let who = match m.role.as_str() {
            "assistant" => "Familiar",
            "system" => "System",
            _ => "You",
        };
        out.push_str(&format!(
            "\n## {} · {}\n\n{}\n",
            who,
            fmt_time(m.created_at),
            m.content
        ));
    }
    out
}

/// A safe download filename derived from the conversation id (alphanumerics/`-`/`_` kept). Never
/// interpolates user text, so the `Content-Disposition` header can't be broken by a title.
fn export_filename(conv_id: &str) -> String {
    let slug: String = conv_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("familiar-{slug}.md")
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Build the Relay chat-completions message array: the global persona system prompt, then the
/// conversation's OPTIONAL per-conversation persona, then OPTIONAL lightweight knowledge, then its
/// current history (oldest-first, incl. the just-stored user turn). Shared by the one-shot
/// [`generate_reply`] and the native [`stream_message`] producer so both send Relay the identical
/// context.
async fn build_messages(state: &AppState, conv_id: &str) -> Vec<ChatMessage> {
    let history = state.store.list_messages(conv_id).await;
    let (persona, knowledge) = state
        .store
        .get_conversation(conv_id)
        .await
        .map(|c| (c.system_prompt, c.knowledge))
        .unwrap_or_default();
    assemble_messages(&state.config.system_prompt, &persona, &knowledge, &history)
}

/// Assemble the Relay message array from the base system prompt, optional per-conversation persona,
/// optional knowledge, and the history. Pure (no I/O) so the prepend rule is unit-testable: empty
/// persona + knowledge reproduces today's behavior EXACTLY (only the base system message), while
/// non-empty knowledge is added after persona and before history.
fn assemble_messages(
    base_system: &str,
    persona: &str,
    knowledge: &str,
    history: &[Message],
) -> Vec<ChatMessage> {
    let persona = persona.trim();
    let knowledge = knowledge.trim();
    let mut messages = Vec::with_capacity(history.len() + 3);
    messages.push(ChatMessage::new("system", base_system.to_string()));
    if !persona.is_empty() {
        messages.push(ChatMessage::new("system", persona.to_string()));
    }
    if !knowledge.is_empty() {
        messages.push(ChatMessage::new(
            "system",
            format!("Reference text for this conversation:\n\n{knowledge}"),
        ));
    }
    for m in history {
        messages.push(ChatMessage::new(m.role.clone(), m.content.clone()));
    }
    messages
}

/// Build the Relay request from the persona system prompt + the conversation's current history,
/// ask Relay, and persist the assistant turn. Any Relay failure degrades to the persisted
/// unavailable note — never a 500. Returns `(relay_ok, reply_created_at, reply_text)` so the caller
/// can refresh `updated_at` AND replay the (already-persisted) reply over SSE. Shared by the send,
/// regenerate, and stream paths.
async fn generate_reply(state: &AppState, conv_id: &str) -> Result<(bool, i64, String), AppError> {
    let messages = build_messages(state, conv_id).await;

    let (reply, ok) = match relay::complete(&state.http, &state.config, &messages).await {
        Ok(text) => (text, true),
        Err(e) => {
            tracing::warn!(error = %e, conversation = %conv_id, "relay call failed — degrading");
            (UNAVAILABLE_NOTE.to_string(), false)
        }
    };

    let reply_at = now_secs();
    state
        .store
        .add_message(&Message {
            id: new_id("msg"),
            conversation_id: conv_id.to_string(),
            role: "assistant".to_string(),
            content: reply.clone(),
            created_at: reply_at,
        })
        .await?;
    Ok((ok, reply_at, reply))
}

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

/// Fetch a prompt template that `sub` owns, or a 404 covering unknown ids and non-owners.
async fn owned_prompt(state: &AppState, id: &str, sub: &str) -> Result<PromptTemplate, AppError> {
    state
        .store
        .get_prompt(id)
        .await
        .filter(|p| p.owner_sub == sub)
        .ok_or_else(|| AppError::NotFound("no such prompt".to_string()))
}

/// Validate and normalize prompt form fields: title is single-line/capped; body is trimmed/capped.
fn normalize_prompt_form(form: &PromptForm) -> Result<(String, String), AppError> {
    if form.title.trim().is_empty() {
        return Err(AppError::InvalidRequest(
            "prompt title is required".to_string(),
        ));
    }
    if form.body.trim().is_empty() {
        return Err(AppError::InvalidRequest(
            "prompt body is required".to_string(),
        ));
    }
    let title = markdown::derive_title(form.title.trim(), PROMPT_TITLE_MAX_CHARS);
    let body = form
        .body
        .trim()
        .chars()
        .take(PROMPT_BODY_MAX_CHARS)
        .collect::<String>();
    Ok((title, body))
}

/// Fetch a proposed action AND its owning conversation, scoped to `sub`. A `NotFound` covers an
/// unknown conversation/action, a non-owner, and an action that does not belong to `{id}` — so
/// existence never leaks across users or conversations.
async fn owned_action(
    state: &AppState,
    conv_id: &str,
    action_id: &str,
    sub: &str,
) -> Result<(Conversation, ProposedAction), AppError> {
    let conv = owned_conversation(state, conv_id, sub).await?;
    let action = state
        .store
        .get_action(action_id)
        .await
        .filter(|a| a.conversation_id == conv.id)
        .ok_or_else(|| AppError::NotFound("no such action".to_string()))?;
    Ok((conv, action))
}

/// A small "pin" glyph (Lucide-style) marking a pinned conversation in the sidebar.
const PIN_SVG: &str = r##"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 17v5"/><path d="M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16a1 1 0 0 0 1 1h12a1 1 0 0 0 1-1v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"/></svg>"##;

const SEND_SVG: &str = r#"<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 19V5"/><path d="m5 12 7-7 7 7"/></svg>"#;
const STOP_SVG: &str = r#"<svg viewBox="0 0 24 24" fill="currentColor" aria-hidden="true"><rect x="7" y="7" width="10" height="10" rx="1.5"/></svg>"#;
const STARTER_PROMPTS: [(&str, &str); 4] = [
    (
        "What can you do?",
        "What can you help me with across the estate?",
    ),
    (
        "Draft a blog post",
        "Draft a short blog post announcing our latest infrastructure update.",
    ),
    (
        "Plan a schedule",
        "Schedule a reminder for tomorrow morning to review the backup logs.",
    ),
    (
        "Compose a mail",
        "Draft a short email to the team summarizing this week's changes.",
    ),
];

fn conv_bucket(now: i64, updated_at: i64) -> (&'static str, &'static str) {
    match now / 86_400 - updated_at / 86_400 {
        0 => ("today", "Today"),
        1 => ("yesterday", "Yesterday"),
        2..=7 => ("week", "Previous 7 days"),
        8..=30 => ("month", "Previous 30 days"),
        _ => ("older", "Older"),
    }
}

/// Render the conversation sidebar list. Each row links to `/?c={id}`; the active one is marked and
/// pinned ones carry a pin glyph (they already sort first, from the store).
fn render_sidebar(convs: &[Conversation], active_id: Option<&str>, now: i64) -> String {
    if convs.is_empty() {
        return r#"<p class="conv-list__empty">No conversations yet.</p>"#.to_string();
    }
    let mut out = String::new();
    let mut current_group: Option<&str> = None;
    for c in convs {
        let (group_key, group_label) = if c.pinned {
            ("pinned", "Pinned")
        } else {
            conv_bucket(now, c.updated_at)
        };
        if current_group != Some(group_key) {
            if current_group.is_some() {
                out.push_str("</section>");
            }
            out.push_str(&format!(
                r#"<section class="conv-group" data-group="{group}">
  <h3 class="conv-group__label">{label}</h3>"#,
                group = group_key,
                label = group_label,
            ));
            current_group = Some(group_key);
        }
        let is_active = active_id == Some(c.id.as_str());
        let pin = if c.pinned {
            format!(
                r#"<span class="conv-item__pin" title="Pinned" aria-label="Pinned">{PIN_SVG}</span>"#
            )
        } else {
            String::new()
        };
        out.push_str(&format!(
            r#"<a class="conv-item{active}" href="/?c={id}" data-conv-id="{id}" data-pinned="{pinned}">
  <span class="conv-item__title">{pin}{title}</span>
</a>"#,
            pinned = c.pinned,
            active = if is_active { " conv-item--active" } else { "" },
            id = esc(&c.id),
            pin = pin,
            title = esc(&c.title),
        ));
    }
    if current_group.is_some() {
        out.push_str("</section>");
    }
    out
}

/// Render the active thread (head + management controls + bubbles + pending action cards +
/// composer).
fn render_thread(
    conv: &Conversation,
    messages: &[Message],
    actions: &[ProposedAction],
    shares: &[ConversationShare],
    prompts: &[PromptTemplate],
    csrf: &str,
) -> String {
    let bubbles = if messages.is_empty() {
        render_thread_welcome(&conv.id, csrf)
    } else {
        messages
            .iter()
            .map(|m| render_bubble(m, &conv.id, csrf))
            .collect::<String>()
    };

    // Only still-`proposed` actions render as interactive confirm cards.
    let cards = actions
        .iter()
        .filter(|a| a.status == ACTION_PROPOSED)
        .map(|a| render_action_card(&conv.id, a, csrf))
        .collect::<String>();

    // Regenerate is only meaningful once the thread ends in an assistant reply.
    let can_regen = messages
        .last()
        .map(|m| m.role == "assistant")
        .unwrap_or(false);
    let regen = if can_regen {
        format!(
            r#"<form class="regen" method="post" action="/api/conversations/{id}/regenerate">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <button class="btn btn-ghost btn-sm" type="submit">Regenerate reply</button>
  </form>"#,
            id = esc(&conv.id),
            csrf = esc(csrf),
        )
    } else {
        String::new()
    };

    let pin_label = if conv.pinned { "Unpin" } else { "Pin" };
    let has_persona = !conv.system_prompt.trim().is_empty();
    let has_knowledge = !conv.knowledge.trim().is_empty();
    let has_share = shares.iter().any(|s| !s.revoked);
    let tuned_chip = if has_persona || has_knowledge {
        r#"<span class="pill pill-accent thread__chip">Tuned</span>"#
    } else {
        ""
    };
    let share_chip = if has_share {
        r#" <span class="pill pill-accent">Active</span>"#
    } else {
        ""
    };
    let customize = render_customize(conv, csrf);
    let knowledge = render_knowledge(conv, csrf);
    let share_controls = render_share_controls(conv, shares, csrf);
    let prompt_picker = render_prompt_picker(prompts);

    format!(
        r#"<div class="thread" data-conv-id="{id}">
  <header class="thread__head">
    <div class="thread__heading">
      <h1 class="thread__title">{title}</h1>
      {tuned_chip}
    </div>
    <div class="thread__actions">
      <details class="menu menu--controls">
        <summary class="btn btn-ghost btn-sm">Persona &amp; knowledge</summary>
        <div class="menu__panel menu__panel--wide">{customize}{knowledge}</div>
      </details>
      <details class="menu menu--share">
        <summary class="btn btn-ghost btn-sm">Share{share_chip}</summary>
        <div class="menu__panel">{share_controls}</div>
      </details>
      <details class="menu menu--more">
        <summary class="btn btn-ghost btn-sm" aria-label="Conversation actions" title="Conversation actions">&#8943;</summary>
        <div class="menu__panel">
          <span class="thread__count">{count} message{plural}</span>
          <form class="rename" method="post" action="/api/conversations/{id}/rename">
            <input type="hidden" name="csrf_token" value="{csrf}">
            <input class="rename__input" type="text" name="title" value="{title}" maxlength="{title_max}" required aria-label="Conversation title">
            <button class="btn btn-ghost btn-sm" type="submit">Rename</button>
          </form>
          <form class="pin" method="post" action="/api/conversations/{id}/pin">
            <input type="hidden" name="csrf_token" value="{csrf}">
            <button class="btn btn-ghost btn-sm" type="submit">{pin_label}</button>
          </form>
          <a class="btn btn-ghost btn-sm menu__link" href="/api/conversations/{id}/export">Export</a>
          <form class="delete" method="post" action="/api/conversations/{id}/delete">
            <input type="hidden" name="csrf_token" value="{csrf}">
            <button class="btn btn-ghost btn-sm btn-danger" type="submit">Delete</button>
          </form>
        </div>
      </details>
    </div>
  </header>
  <div class="thread__scroll" tabindex="0" role="log" aria-label="Conversation">
    <div class="thread__stream">
      <div class="messages">
        {bubbles}
      </div>
      {cards}
      {regen}
    </div>
  </div>
  <form class="composer" method="post" action="/api/conversations/{id}/messages">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <div class="composer__box">
      <textarea class="composer__input" name="content" rows="1" maxlength="8000" required placeholder="Message Familiar&hellip;"></textarea>
      <div class="composer__actions">
        <div class="composer__tools">{prompt_picker}</div>
        <div class="composer__buttons">
          <button class="btn composer__stop" type="button" hidden aria-label="Stop generating">{stop_svg}</button>
          <button class="btn btn-primary composer__send" type="submit" aria-label="Send message">{send_svg}</button>
        </div>
      </div>
    </div>
    <p class="composer__note">Familiar answers over the sovereign model gateway.</p>
  </form>
</div>"#,
        title = esc(&conv.title),
        tuned_chip = tuned_chip,
        share_chip = share_chip,
        count = messages.len(),
        plural = if messages.len() == 1 { "" } else { "s" },
        customize = customize,
        knowledge = knowledge,
        share_controls = share_controls,
        pin_label = pin_label,
        bubbles = bubbles,
        cards = cards,
        regen = regen,
        prompt_picker = prompt_picker,
        id = esc(&conv.id),
        csrf = esc(csrf),
        title_max = TITLE_MAX_CHARS,
        stop_svg = STOP_SVG,
        send_svg = SEND_SVG,
    )
}

fn render_thread_welcome(conv_id: &str, csrf: &str) -> String {
    let mut chips = String::new();
    for (label, content) in STARTER_PROMPTS {
        chips.push_str(&format!(
            r#"<form method="post" action="/api/conversations/{id}/messages">
      <input type="hidden" name="csrf_token" value="{csrf}">
      <button class="chip" type="submit" name="content" value="{content}">{label}</button>
    </form>"#,
            id = esc(conv_id),
            csrf = esc(csrf),
            content = esc(content),
            label = esc(label),
        ));
    }

    format!(
        r#"<div class="thread__hint thread-welcome">
  <h2 class="thread-welcome__title">How can Familiar help?</h2>
  <p class="thread-welcome__sub">Ask about the estate, draft posts and mail, or plan schedules.</p>
  <div class="thread-welcome__chips">
    {chips}
  </div>
</div>"#,
        chips = chips,
    )
}

/// Render the persona panel: one-click preset personas + a free-text system prompt field. Every
/// interpolated string is escaped; the presets post a stable `preset` id (resolved server-side).
fn render_customize(conv: &Conversation, csrf: &str) -> String {
    let mut presets = String::new();
    for (pid, label, _prompt) in PERSONA_PRESETS {
        presets.push_str(&format!(
            r#"<form class="customize__preset" method="post" action="/api/conversations/{id}/customize">
        <input type="hidden" name="csrf_token" value="{csrf}">
        <input type="hidden" name="preset" value="{pid}">
        <button class="btn btn-ghost btn-sm" type="submit">{label}</button>
      </form>"#,
            id = esc(&conv.id),
            csrf = esc(csrf),
            pid = esc(pid),
            label = esc(label),
        ));
    }

    let has_persona = !conv.system_prompt.trim().is_empty();
    format!(
        r#"<section class="panelblock">
  <h3 class="panelblock__title">Persona{badge}</h3>
  <div class="customize__presets">
    <span class="customize__label">Presets</span>
    {presets}
  </div>
  <form class="customize__form" method="post" action="/api/conversations/{id}/customize">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <textarea class="customize__input" name="system_prompt" rows="3" maxlength="{max}" placeholder="Optional system prompt for this conversation (e.g. tone, role, constraints)&hellip;" aria-label="Conversation system prompt">{persona}</textarea>
    <div class="customize__actions">
      <span class="customize__hint">Prepended to every reply in this chat. Leave empty for the default assistant.</span>
      <button class="btn btn-ghost btn-sm" type="submit">Save persona</button>
    </div>
  </form>
</section>"#,
        badge = if has_persona {
            r#" <span class="pill pill-accent">Active</span>"#
        } else {
            ""
        },
        presets = presets,
        id = esc(&conv.id),
        csrf = esc(csrf),
        max = SYSTEM_PROMPT_MAX_CHARS,
        persona = esc(&conv.system_prompt),
    )
}

/// Render the lightweight per-conversation knowledge panel.
fn render_knowledge(conv: &Conversation, csrf: &str) -> String {
    let has_knowledge = !conv.knowledge.trim().is_empty();
    format!(
        r#"<section class="panelblock">
  <h3 class="panelblock__title">Knowledge{badge}</h3>
  <form class="knowledge__form" method="post" action="/api/conversations/{id}/knowledge">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <textarea class="knowledge__input" name="knowledge" rows="4" maxlength="{max}" placeholder="Reference text Familiar should use in this conversation&hellip;" aria-label="Conversation knowledge">{knowledge}</textarea>
    <div class="knowledge__actions">
      <span class="knowledge__hint">Injected as reference context before the chat history. Empty clears it.</span>
      <button class="btn btn-ghost btn-sm" type="submit">Save knowledge</button>
    </div>
  </form>
</section>"#,
        badge = if has_knowledge {
            r#" <span class="pill pill-accent">Active</span>"#
        } else {
            ""
        },
        id = esc(&conv.id),
        csrf = esc(csrf),
        max = KNOWLEDGE_MAX_CHARS,
        knowledge = esc(&conv.knowledge),
    )
}

/// Render the owner-only share controls for the active conversation.
fn render_share_controls(conv: &Conversation, shares: &[ConversationShare], csrf: &str) -> String {
    let active: Vec<&ConversationShare> = shares.iter().filter(|s| !s.revoked).collect();
    let links = if active.is_empty() {
        r#"<p class="sharebox__empty">No active share links.</p>"#.to_string()
    } else {
        active
            .iter()
            .map(|s| {
                let path = format!("/share/{}", s.token);
                format!(
                    r#"<div class="sharebox__link">
      <a href="{path}" target="_blank" rel="noopener noreferrer">{path}</a>
      <form method="post" action="/api/conversations/{id}/shares/{token}/revoke">
        <input type="hidden" name="csrf_token" value="{csrf}">
        <button class="btn btn-ghost btn-sm btn-danger" type="submit">Revoke</button>
      </form>
    </div>"#,
                    path = esc(&path),
                    id = esc(&conv.id),
                    token = esc(&s.token),
                    csrf = esc(csrf),
                )
            })
            .collect::<String>()
    };

    format!(
        r#"<div class="sharebox">
  <form class="sharebox__create" method="post" action="/api/conversations/{id}/share">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <button class="btn btn-ghost btn-sm" type="submit">Create share link</button>
  </form>
  <div class="sharebox__links">{links}</div>
</div>"#,
        id = esc(&conv.id),
        csrf = esc(csrf),
        links = links,
    )
}

/// Render the prompt insert control inside the composer.
fn render_prompt_picker(prompts: &[PromptTemplate]) -> String {
    if prompts.is_empty() {
        return r#"<div class="prompt-picker"><a class="btn btn-ghost btn-sm" href="/prompts">Prompts</a><span class="composer__hint">Familiar answers over the sovereign model gateway.</span></div>"#.to_string();
    }

    let mut options = String::new();
    let mut bodies = String::new();
    for p in prompts {
        options.push_str(&format!(
            r#"<option value="{id}">{title}</option>"#,
            id = esc(&p.id),
            title = esc(&p.title),
        ));
        bodies.push_str(&format!(
            r#"<div data-prompt-id="{id}">{body}</div>"#,
            id = esc(&p.id),
            body = esc(&p.body),
        ));
    }

    format!(
        r#"<div class="prompt-picker">
      <select class="prompt-picker__select" aria-label="Saved prompts">{options}</select>
      <button class="btn btn-ghost btn-sm prompt-picker__insert" type="button">Insert</button>
      <a class="btn btn-ghost btn-sm" href="/prompts">Prompts</a>
      <div class="prompt-picker__bodies" hidden>{bodies}</div>
    </div>"#,
        options = options,
        bodies = bodies,
    )
}

/// Render all saved prompts on the prompt-library page.
fn render_prompts(prompts: &[PromptTemplate], csrf: &str) -> String {
    if prompts.is_empty() {
        return r#"<div class="prompt-card prompt-card--empty">No saved prompts yet.</div>"#
            .to_string();
    }

    prompts
        .iter()
        .map(|p| {
            format!(
                r#"<article class="prompt-card">
  <form class="prompt-card__form" method="post" action="/api/prompts/{id}">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <label class="prompt-editor__label" for="{id}-title">Title</label>
    <input id="{id}-title" class="prompt-editor__input" type="text" name="title" value="{title}" maxlength="{title_max}" required>
    <label class="prompt-editor__label" for="{id}-body">Body</label>
    <textarea id="{id}-body" class="prompt-editor__textarea" name="body" rows="6" maxlength="{body_max}" required>{body}</textarea>
    <div class="prompt-card__actions">
      <span class="prompt-card__meta">Saved {created}</span>
      <button class="btn btn-ghost btn-sm" type="submit">Update</button>
    </div>
  </form>
  <form class="prompt-card__delete" method="post" action="/api/prompts/{id}/delete">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <button class="btn btn-ghost btn-sm btn-danger" type="submit">Delete</button>
  </form>
</article>"#,
                id = esc(&p.id),
                csrf = esc(csrf),
                title = esc(&p.title),
                body = esc(&p.body),
                created = esc(&fmt_time(p.created_at)),
                title_max = PROMPT_TITLE_MAX_CHARS,
                body_max = PROMPT_BODY_MAX_CHARS,
            )
        })
        .collect::<String>()
}

/// Public no-SSO share page. All conversation/message text is escaped text, not rendered markdown.
fn render_public_share(
    conv: &Conversation,
    messages: &[Message],
    share: &ConversationShare,
    locale: odyssey::Locale,
    theme: &str,
) -> String {
    let bubbles = if messages.is_empty() {
        r#"<div class="thread__hint">No messages in this shared conversation.</div>"#.to_string()
    } else {
        messages.iter().map(render_share_bubble).collect::<String>()
    };
    let meta = format!(
        "{} message{} · shared {}",
        messages.len(),
        if messages.len() == 1 { "" } else { "s" },
        fmt_time(share.created_at)
    );
    SHARE_HTML
        .replace("{{CSS}}", app_css())
        .replace("{{LANG}}", locale.bcp47())
        .replace("{{THEME}}", odyssey::html_theme_attr(theme))
        .replace("{{COLOR_SCHEME}}", odyssey::color_scheme_meta(theme))
        .replace("{{GLYPH}}", SHIELD_SVG)
        .replace("{{TITLE}}", &esc(&conv.title))
        .replace("{{META}}", &esc(&meta))
        .replace("{{MESSAGES}}", &bubbles)
}

fn render_share_bubble(m: &Message) -> String {
    let (role_class, role_label) = if m.role == "assistant" {
        ("assistant", "Familiar")
    } else if m.role == "system" {
        ("system", "System")
    } else {
        ("user", "You")
    };
    format!(
        r#"<div class="msg msg--{cls}">
  <div class="msg__meta"><span class="msg__role">{label}</span><span class="msg__time">{time}</span></div>
  <div class="msg__body"><p>{body}</p></div>
</div>"#,
        cls = role_class,
        label = role_label,
        time = esc(&fmt_time(m.created_at)),
        body = esc(&m.content),
    )
}

/// Render one pending proposed-action confirm card: the drafted title/body preview, the sibling
/// deep link (transparency), and CSRF-guarded Confirm / Dismiss forms. All producer/model text is
/// escaped; the body is rendered through the same sanitizer as an assistant reply.
fn render_action_card(conv_id: &str, action: &ProposedAction, csrf: &str) -> String {
    // Re-hydrate the typed kind for its label/app name; fall back gracefully on an unknown string.
    let kind = actions::ActionKind::from_str(&action.kind);
    let (label, app) = match kind {
        Some(k) => (k.label(), k.app_name()),
        None => ("action", "the app"),
    };

    // Kind-specific meta line (schedule time / mail recipient).
    let meta = match (kind, action.extra.trim()) {
        (Some(actions::ActionKind::Schedule), w) if !w.is_empty() => {
            format!(r#"<div class="action-card__meta">When: {}</div>"#, esc(w))
        }
        (Some(actions::ActionKind::Mail), to) if !to.is_empty() => {
            format!(r#"<div class="action-card__meta">To: {}</div>"#, esc(to))
        }
        _ => String::new(),
    };

    format!(
        r#"<div class="action-card action-card--{kind_cls}">
  <div class="action-card__head">
    <span class="action-card__badge">Proposed {label}</span>
    <span class="action-card__title">{title}</span>
  </div>
  {meta}
  <div class="action-card__body markdown">{body}</div>
  <div class="action-card__actions">
    <form method="post" action="/api/conversations/{cid}/actions/{aid}/confirm">
      <input type="hidden" name="csrf_token" value="{csrf}">
      <button class="btn btn-primary btn-sm" type="submit">Confirm &amp; open in {app}</button>
    </form>
    <form method="post" action="/api/conversations/{cid}/actions/{aid}/dismiss">
      <input type="hidden" name="csrf_token" value="{csrf}">
      <button class="btn btn-ghost btn-sm" type="submit">Dismiss</button>
    </form>
    <a class="action-card__link" href="{link}" target="_blank" rel="noopener noreferrer">Preview link</a>
  </div>
</div>"#,
        kind_cls = esc(&action.kind),
        label = label,
        title = esc(&action.title),
        meta = meta,
        body = markdown::render_html(&action.body),
        cid = esc(conv_id),
        aid = esc(&action.id),
        csrf = esc(csrf),
        app = esc(app),
        link = esc(&action.deep_link),
    )
}

/// Render one message bubble. User content is escaped text (whitespace preserved via CSS); the
/// assistant reply is sanitized markdown.
fn render_bubble(m: &Message, conv_id: &str, csrf: &str) -> String {
    let (role_class, role_label, body) = if m.role == "assistant" {
        ("assistant", "Familiar", markdown::render_html(&m.content))
    } else if m.role == "system" {
        ("system", "System", format!("<p>{}</p>", esc(&m.content)))
    } else {
        ("user", "You", format!("<p>{}</p>", esc(&m.content)))
    };
    let edit = if m.role == "user" {
        format!(
            r#"<details class="msg__editwrap"><summary class="msg__edit" role="button">Edit</summary><form class="msg__editform" method="post" action="/api/conversations/{cid}/messages/{mid}/edit"><input type="hidden" name="csrf_token" value="{csrf}"><textarea class="msg__editinput" name="content" rows="2" maxlength="8000" required>{content}</textarea><button class="btn btn-primary btn-sm" type="submit">Save &amp; submit</button></form></details>"#,
            cid = esc(conv_id),
            mid = esc(&m.id),
            csrf = esc(csrf),
            content = esc(&m.content),
        )
    } else {
        String::new()
    };
    format!(
        r#"<div class="msg msg--{cls}" data-message-id="{mid}">
  <div class="msg__meta"><span class="msg__role">{label}</span><span class="msg__time">{time}</span><button class="msg__copy" type="button" aria-label="Copy message">Copy</button>{edit}</div>
  <div class="msg__body markdown">{body}</div>
</div>"#,
        cls = role_class,
        mid = esc(&m.id),
        label = role_label,
        time = esc(&fmt_time(m.created_at)),
        edit = edit,
        body = body,
    )
}

/// Render the empty state (no conversation selected/exists) with a New-chat call to action.
fn render_empty(csrf: &str) -> String {
    format!(
        r#"<div class="empty-chat">
  <div class="empty-chat__glyph" aria-hidden="true">{shield}</div>
  <h1 class="empty-chat__title">Familiar</h1>
  <p class="empty-chat__sub">Your Steadholme operator assistant. Open a new chat to begin.</p>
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

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str, at: i64) -> Message {
        Message {
            id: format!("msg_{role}_{at}"),
            conversation_id: "conv_1".to_string(),
            role: role.to_string(),
            content: content.to_string(),
            created_at: at,
        }
    }

    fn conv(title: &str, persona: &str) -> Conversation {
        Conversation {
            id: "conv_1".to_string(),
            user_sub: "u1".to_string(),
            title: title.to_string(),
            pinned: false,
            system_prompt: persona.to_string(),
            knowledge: String::new(),
            created_at: 1_700_000_000,
            updated_at: 1_700_000_000,
        }
    }

    fn sidebar_conv(id: &str, title: &str, pinned: bool, updated_at: i64) -> Conversation {
        Conversation {
            id: id.to_string(),
            user_sub: "u1".to_string(),
            title: title.to_string(),
            pinned,
            system_prompt: String::new(),
            knowledge: String::new(),
            created_at: updated_at,
            updated_at,
        }
    }

    fn active_share() -> ConversationShare {
        ConversationShare {
            token: "share_tok".to_string(),
            conversation_id: "conv_1".to_string(),
            created_at: 1_700_000_050,
            revoked: false,
        }
    }

    #[test]
    fn conv_bucket_uses_utc_day_windows() {
        let now = 100 * 86_400;
        assert_eq!(conv_bucket(now, now), ("today", "Today"));
        assert_eq!(conv_bucket(now, now - 86_400), ("yesterday", "Yesterday"));
        assert_eq!(
            conv_bucket(now, now - 7 * 86_400),
            ("week", "Previous 7 days")
        );
        assert_eq!(
            conv_bucket(now, now - 30 * 86_400),
            ("month", "Previous 30 days")
        );
        assert_eq!(conv_bucket(now, now - 31 * 86_400), ("older", "Older"));
    }

    #[test]
    fn render_sidebar_groups_conversations_and_preserves_hooks() {
        let now = 100 * 86_400;
        let convs = vec![
            sidebar_conv("pin", "Pinned <one>", true, now - 40 * 86_400),
            sidebar_conv("today", "Today", false, now),
            sidebar_conv("yesterday", "Yesterday", false, now - 86_400),
            sidebar_conv("week", "Week", false, now - 7 * 86_400),
            sidebar_conv("month", "Month", false, now - 30 * 86_400),
            sidebar_conv("older", "Older", false, now - 31 * 86_400),
        ];

        let html = render_sidebar(&convs, Some("today"), now);

        for group in ["pinned", "today", "yesterday", "week", "month", "older"] {
            assert!(
                html.contains(&format!(r#"data-group="{group}""#)),
                "missing group {group}: {html}"
            );
        }
        assert!(
            html.contains(
                r#"<a class="conv-item conv-item--active" href="/?c=today" data-conv-id="today" data-pinned="false">"#
            ),
            "active item keeps chat.js hooks: {html}"
        );
        assert!(
            html.contains(r#"<span class="conv-item__title">Pinned &lt;one&gt;</span>"#)
                || html.contains("Pinned &lt;one&gt;"),
            "title escaped: {html}"
        );
        assert!(
            !html.contains("conv-item__time"),
            "inline timestamps removed"
        );
    }

    #[test]
    fn render_thread_uses_app_shell_markup_and_welcome_forms() {
        let mut c = conv("Ops <chat>", "Be terse.");
        c.knowledge = "Runbook".to_string();
        let shares = [active_share()];

        let html = render_thread(&c, &[], &[], &shares, &[], "csrf<&>");

        assert!(html.contains(r#"<header class="thread__head">"#));
        assert!(html.contains(r#"class="menu menu--controls""#));
        assert!(html.contains("Persona &amp; knowledge"));
        assert!(html.contains(r#"class="menu menu--share""#));
        assert!(html.contains(r#"class="menu menu--more""#));
        assert!(html.contains(r#"class="thread__scroll" tabindex="0" role="log""#));
        assert!(html.contains(r#"class="pill pill-accent thread__chip">Tuned</span>"#));
        assert!(html.contains(r#"<section class="panelblock">"#));
        assert!(html.contains(r#"<div class="sharebox">"#));
        assert!(!html.contains("customize__summary"));
        assert!(!html.contains("knowledge__summary"));
        assert!(!html.contains("sharebox__summary"));
        assert!(html.contains(r#"class="thread__hint thread-welcome""#));
        assert_eq!(
            html.matches(r#"class="chip""#).count(),
            STARTER_PROMPTS.len()
        );
        assert!(
            html.contains(r#"name="content" value="What can you help me with across the estate?""#)
        );
        assert!(html.contains(r#"rows="1" maxlength="8000""#));
        assert!(html.contains(r#"aria-label="Stop generating""#));
        assert!(html.contains(r#"aria-label="Send message""#));
        assert!(html.contains(r#"action="/api/conversations/conv_1/rename""#));
        assert!(html.contains(r#"action="/api/conversations/conv_1/pin""#));
        assert!(html.contains(r#"action="/api/conversations/conv_1/delete""#));
    }

    #[test]
    fn public_share_shell_uses_locale_bcp47_tag() {
        let html = render_public_share(
            &conv("Shared", ""),
            &[],
            &active_share(),
            odyssey::Locale::Zh,
            "light",
        );

        assert!(html.contains(r#"<html lang="zh-Hans">"#));
    }

    /// An empty persona reproduces today's behavior EXACTLY: one leading `system` message (the base
    /// prompt), then the history verbatim.
    #[test]
    fn assemble_messages_without_persona_matches_legacy() {
        let history = [msg("user", "hi", 1), msg("assistant", "hello", 2)];
        let out = assemble_messages("BASE", "   ", "   ", &history);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, "system");
        assert_eq!(out[0].content, "BASE");
        assert_eq!(out[1].role, "user");
        assert_eq!(out[2].role, "assistant");
    }

    /// A non-empty persona is prepended as a SECOND `system` message right after the base one, ahead
    /// of the history.
    #[test]
    fn assemble_messages_prepends_persona() {
        let history = [msg("user", "hi", 1)];
        let out = assemble_messages("BASE", "Answer as a pirate.", "", &history);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, "system");
        assert_eq!(out[0].content, "BASE");
        assert_eq!(out[1].role, "system");
        assert_eq!(out[1].content, "Answer as a pirate.");
        assert_eq!(out[2].role, "user");
        assert_eq!(out[2].content, "hi");
    }

    /// Knowledge is inserted as an additional system message after persona and before history.
    #[test]
    fn assemble_messages_prepends_knowledge_after_persona() {
        let history = [msg("user", "what is prod?", 1)];
        let out = assemble_messages("BASE", "Be terse.", "prod = blue cluster", &history);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].content, "BASE");
        assert_eq!(out[1].content, "Be terse.");
        assert_eq!(out[2].role, "system");
        assert!(out[2].content.contains("Reference text"));
        assert!(out[2].content.contains("prod = blue cluster"));
        assert_eq!(out[3].role, "user");
    }

    /// The transcript is Markdown: a title heading, a per-message section for each role, and the raw
    /// content kept verbatim (the response headers keep it inert — see `export_conversation`).
    #[test]
    fn transcript_markdown_labels_roles_and_keeps_content() {
        let c = conv("My chat", "Be terse.");
        let history = [
            msg("user", "Tell me <b>everything</b>", 1_700_000_100),
            msg("assistant", "Here is **markdown**", 1_700_000_200),
        ];
        let md = render_transcript_markdown(&c, &history);
        assert!(md.starts_with("# My chat"), "title heading first: {md}");
        assert!(md.contains("2 messages"));
        assert!(
            md.contains("**Persona:** Be terse."),
            "persona noted when set"
        );
        assert!(md.contains("## You · "));
        assert!(md.contains("## Familiar · "));
        // Content is preserved verbatim (it is Markdown; the download headers keep it inert).
        assert!(md.contains("Tell me <b>everything</b>"));
        assert!(md.contains("Here is **markdown**"));
    }

    /// The export filename never carries characters that could break the Content-Disposition header.
    #[test]
    fn export_filename_is_safe() {
        assert_eq!(export_filename("conv_abc-123"), "familiar-conv_abc-123.md");
        let f = export_filename("conv\"/;\n x");
        assert!(f.starts_with("familiar-conv"));
        assert!(!f.contains('"') && !f.contains('/') && !f.contains(';') && !f.contains('\n'));
    }
}
