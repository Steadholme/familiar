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
}
