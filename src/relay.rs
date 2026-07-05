//! The Relay client: turn a conversation into a chat-completions call and extract the reply.
//!
//! Familiar is a thin chat surface over Relay (the sovereign OpenAI-compatible gateway). This
//! module POSTs `{model, messages, stream:false}` to `RELAY_URL` with an optional
//! `Authorization: Bearer FAMILIAR_RELAY_KEY` and pulls `choices[0].message.content` out of the
//! OpenAI-shaped response. Relay always answers SOMETHING (a real upstream, or its deterministic
//! offline stub), but if Relay itself is unreachable / errors / returns an unexpected shape, this
//! returns `Err` — the handler then renders a graceful "assistant unavailable" note and NEVER 500s.
//! reqwest uses rustls (NO OpenSSL).

use serde::Serialize;

use crate::config::Config;

/// One chat message in the Relay request (`role` is `system` | `user` | `assistant`).
#[derive(Clone, Debug, Serialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        ChatMessage {
            role: role.into(),
            content: content.into(),
        }
    }
}

/// A Relay call failure (network, non-2xx, or an unparseable/empty completion). The handler treats
/// any of these the same way: store + show a graceful unavailable note.
#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("relay request failed: {0}")]
    Request(String),
    #[error("relay returned {0}: {1}")]
    Status(u16, String),
    #[error("relay returned an unexpected response shape")]
    Shape,
}

/// Call Relay with `messages` and return the assistant reply text.
///
/// `stream` is forced off (Familiar renders non-streaming). On success returns the trimmed
/// `choices[0].message.content`. A blank content, a non-2xx status, a transport error, or a missing
/// field all map to a `RelayError` so the caller can degrade gracefully.
pub async fn complete(
    client: &reqwest::Client,
    config: &Config,
    messages: &[ChatMessage],
) -> Result<String, RelayError> {
    let payload = serde_json::json!({
        "model": config.relay_model,
        "messages": messages,
        "stream": false,
    });

    let mut request = client.post(&config.relay_url).json(&payload);
    if !config.relay_key.is_empty() {
        request = request.bearer_auth(&config.relay_key);
    }

    let resp = request
        .send()
        .await
        .map_err(|e| RelayError::Request(e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| RelayError::Request(e.to_string()))?;
    if !status.is_success() {
        return Err(RelayError::Status(
            status.as_u16(),
            text.chars().take(200).collect::<String>(),
        ));
    }

    parse_reply(&text)
}

/// Open a NATIVE streaming chat-completions call against Relay.
///
/// POSTs `{model, messages, stream:true}` with `Accept: text/event-stream` and the optional bearer
/// key, and returns the raw streaming [`reqwest::Response`] once Relay answers `2xx` — the caller
/// then reads Relay's unbuffered OpenAI `chat.completion.chunk` SSE body incrementally and relays
/// the `delta.content` tokens to the browser. A transport error or a non-2xx status maps to a
/// [`RelayError`] so the caller can fall back to the one-shot [`complete`] path (never a 500).
pub async fn open_stream(
    client: &reqwest::Client,
    config: &Config,
    messages: &[ChatMessage],
) -> Result<reqwest::Response, RelayError> {
    let payload = serde_json::json!({
        "model": config.relay_model,
        "messages": messages,
        "stream": true,
    });

    let mut request = client
        .post(&config.relay_url)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .json(&payload);
    if !config.relay_key.is_empty() {
        request = request.bearer_auth(&config.relay_key);
    }

    let resp = request
        .send()
        .await
        .map_err(|e| RelayError::Request(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(RelayError::Status(
            status.as_u16(),
            text.chars().take(200).collect::<String>(),
        ));
    }
    Ok(resp)
}

/// Extract the assistant `delta.content` text from one OpenAI SSE `data:` payload (the JSON body of
/// a `chat.completion.chunk`). Returns `None` for the terminal `[DONE]` sentinel, the role-only /
/// finish-reason / usage chunks (which carry no `delta.content`), or an unparseable payload — so a
/// malformed or non-content line is skipped rather than corrupting the assembled reply. The caller
/// concatenates every returned fragment to reproduce the full reply.
pub fn parse_delta(payload: &str) -> Option<String> {
    if payload == "[DONE]" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(payload).ok()?;
    v["choices"][0]["delta"]["content"]
        .as_str()
        .map(str::to_string)
}

/// Single-prompt completion for the flow engine: wraps [`complete`] with one user message and
/// flattens the typed error to a `String` (the engine records it as a degraded step). This is the
/// only Relay seam the `/flows` route group uses — cascade's standalone single-prompt client is now
/// this thin wrapper over Familiar's message-array [`complete`].
pub async fn complete_prompt(
    client: &reqwest::Client,
    config: &Config,
    prompt: &str,
) -> Result<String, String> {
    complete(client, config, &[ChatMessage::new("user", prompt)])
        .await
        .map_err(|e| e.to_string())
}

/// Pull `choices[0].message.content` from an OpenAI-shaped completion body.
fn parse_reply(body: &str) -> Result<String, RelayError> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|_| RelayError::Shape)?;
    let content = v["choices"][0]["message"]["content"]
        .as_str()
        .ok_or(RelayError::Shape)?
        .trim()
        .to_string();
    if content.is_empty() {
        return Err(RelayError::Shape);
    }
    Ok(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_openai_shape() {
        let body = r#"{"choices":[{"message":{"role":"assistant","content":"  hello there  "}}]}"#;
        assert_eq!(parse_reply(body).unwrap(), "hello there");
    }

    #[test]
    fn rejects_missing_content() {
        assert!(matches!(
            parse_reply(r#"{"choices":[]}"#),
            Err(RelayError::Shape)
        ));
        assert!(matches!(parse_reply("not json"), Err(RelayError::Shape)));
        assert!(matches!(
            parse_reply(r#"{"choices":[{"message":{"content":"   "}}]}"#),
            Err(RelayError::Shape)
        ));
    }

    #[test]
    fn parse_delta_pulls_content_and_skips_the_rest() {
        // A content chunk yields exactly its (space-preserving) token.
        assert_eq!(
            parse_delta(
                r#"{"object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":"hello "},"finish_reason":null}]}"#
            ),
            Some("hello ".to_string())
        );
        // The role-only, finish, usage, and `[DONE]` frames carry no content — all skipped.
        assert_eq!(
            parse_delta(
                r#"{"choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#
            ),
            None
        );
        assert_eq!(
            parse_delta(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#),
            None
        );
        assert_eq!(
            parse_delta(r#"{"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":2}}"#),
            None
        );
        assert_eq!(parse_delta("[DONE]"), None);
        assert_eq!(parse_delta("not json"), None);
    }

    /// Concatenating every `parse_delta` fragment of an OpenAI chunk stream reproduces the reply
    /// byte-for-byte (the invariant the browser relies on while streaming).
    #[test]
    fn parse_delta_concatenation_is_lossless() {
        let stream = [
            r#"{"choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"The "},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"estate "},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"is sovereign."},"finish_reason":null}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            "[DONE]",
        ];
        let assembled: String = stream.iter().filter_map(|p| parse_delta(p)).collect();
        assert_eq!(assembled, "The estate is sovereign.");
    }
}
