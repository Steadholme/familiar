//! Assistant ACTION tools: deterministic intent routing + draft + deep-link building.
//!
//! Familiar can PROPOSE an action from a chat message — "draft a blog post", "schedule <when>",
//! "draft a reply/mail" — but it NEVER commits to a sibling service on its own. The sibling write
//! APIs (inkwell/almanac/corvid) now sit behind the gateway and require a valid `X-Auth-Sig` that
//! Familiar cannot forge, so this module instead:
//!
//! 1. routes the message to an [`Intent`] with a small, DETERMINISTIC parser (slash-commands like
//!    `/blog`, `/schedule`, `/mail`, plus a few natural-language prefixes) — no model call, so the
//!    routing is pure and unit-testable;
//! 2. turns the intent + an optional model-drafted body into a [`Draft`] (title/body/when/recipient);
//! 3. builds a DEEP LINK to the real sibling compose form with the content prefilled via query
//!    params (`blog.w33d.xyz/new?title=..&body=..`, `cal.w33d.xyz/new?..`, `mail.w33d.xyz/compose?..`).
//!
//! The user reviews the draft on a CONFIRM card and commits in the real app THROUGH the gateway —
//! Familiar only records the proposal + the confirm/dismiss decision (see [`crate::store`]). The
//! routing and link-building are the security-relevant, test-covered surface here.

/// Which sibling surface an action targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionKind {
    /// A blog post → inkwell (`blog.w33d.xyz`).
    Blog,
    /// A calendar event → almanac (`cal.w33d.xyz`).
    Schedule,
    /// An email → corvid (`mail.w33d.xyz`).
    Mail,
}

impl ActionKind {
    /// The stable string persisted in the `actions.kind` column.
    pub fn as_str(&self) -> &'static str {
        match self {
            ActionKind::Blog => "blog",
            ActionKind::Schedule => "schedule",
            ActionKind::Mail => "mail",
        }
    }

    /// Parse the persisted string back into a kind.
    pub fn from_str(s: &str) -> Option<ActionKind> {
        match s {
            "blog" => Some(ActionKind::Blog),
            "schedule" => Some(ActionKind::Schedule),
            "mail" => Some(ActionKind::Mail),
            _ => None,
        }
    }

    /// Human label for the proposed thing (used in the card + narration).
    pub fn label(&self) -> &'static str {
        match self {
            ActionKind::Blog => "blog post",
            ActionKind::Schedule => "calendar event",
            ActionKind::Mail => "email",
        }
    }

    /// The sibling app the deep link opens (shown on the confirm button).
    pub fn app_name(&self) -> &'static str {
        match self {
            ActionKind::Blog => "Inkwell",
            ActionKind::Schedule => "Almanac",
            ActionKind::Mail => "Corvid",
        }
    }
}

/// A routed intent: the kind plus the extracted free-text slots. `topic` seeds the title/body,
/// `when` is the schedule time phrase, `recipient` is the mail addressee. Slots the parser could
/// not fill stay empty (the user completes them in the sibling compose form).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Intent {
    pub kind: ActionKind,
    pub topic: String,
    pub when: String,
    pub recipient: String,
}

impl Intent {
    fn blog(topic: &str) -> Intent {
        Intent {
            kind: ActionKind::Blog,
            topic: topic.trim().to_string(),
            when: String::new(),
            recipient: String::new(),
        }
    }

    fn schedule(when: &str, topic: &str) -> Intent {
        Intent {
            kind: ActionKind::Schedule,
            topic: topic.trim().to_string(),
            when: when.trim().to_string(),
            recipient: String::new(),
        }
    }

    fn mail(recipient: &str, topic: &str) -> Intent {
        Intent {
            kind: ActionKind::Mail,
            topic: topic.trim().to_string(),
            when: String::new(),
            recipient: recipient.trim().to_string(),
        }
    }
}

/// Route a chat message to an action [`Intent`], or `None` when it is an ordinary chat turn.
///
/// DETERMINISTIC + pure — no model call. Slash-commands are the precise path; a few
/// natural-language prefixes are a best-effort convenience that still yield an editable draft (any
/// unfilled slot — the mail recipient, the event time — is completed by the user in the sibling
/// compose form).
///
/// Slash grammar (`|` separates the slots):
/// - `/blog <topic>`
/// - `/schedule <when> | <title>`  (no `|` → the whole tail is the time phrase)
/// - `/mail <to> | <subject>`  /  `/reply <to> | <subject>`
pub fn route_intent(raw: &str) -> Option<Intent> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }

    // --- explicit slash-commands (highest priority) ------------------------
    if let Some(rest) = strip_cmd(text, "/blog") {
        return Some(Intent::blog(rest));
    }
    if let Some(rest) = strip_cmd(text, "/schedule") {
        let (when, title) = split_pipe(rest);
        // With no `|`, the whole tail is the time phrase; reuse it as the title too.
        let title = if title.is_empty() { when } else { title };
        return Some(Intent::schedule(when, title));
    }
    if let Some(rest) = strip_cmd(text, "/mail").or_else(|| strip_cmd(text, "/reply")) {
        let (to, subject) = split_pipe(rest);
        return Some(Intent::mail(to, subject));
    }

    // --- natural-language prefixes -----------------------------------------
    let lower = text.to_ascii_lowercase();
    let is_draft_verb =
        lower.starts_with("draft") || lower.starts_with("write") || lower.starts_with("compose");

    // Blog: "... blog post ..." behind a draft verb.
    if is_draft_verb && lower.contains("blog post") {
        let topic = after_word(text, "about")
            .or_else(|| after_word(text, "on"))
            .or_else(|| after_phrase(text, "blog post"))
            .unwrap_or_default();
        return Some(Intent::blog(&topic));
    }

    // Mail: a draft verb + a mail noun ("reply" / "email" / "mail").
    if is_draft_verb
        && (lower.contains("reply") || lower.contains("email") || lower.contains("mail"))
    {
        let recipient = after_word(text, "to")
            .map(|s| first_token(&s))
            .unwrap_or_default();
        let subject = after_word(text, "about")
            .or_else(|| after_word(text, "regarding"))
            .unwrap_or_default();
        return Some(Intent::mail(&recipient, &subject));
    }

    // Schedule: leading "schedule ...".
    if let Some(rest) = strip_word(text, "schedule") {
        let topic = after_word(rest, "about").unwrap_or_else(|| rest.to_string());
        return Some(Intent::schedule("", &topic));
    }

    None
}

/// A drafted action ready to render + deep-link. `title` seeds the sibling's title/subject; `body`
/// is the drafted markdown/text; `when`/`recipient` fill the schedule/mail-only slots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    pub kind: ActionKind,
    pub title: String,
    pub body: String,
    pub when: String,
    pub recipient: String,
}

/// Build a [`Draft`] from an [`Intent`] and an OPTIONAL model-drafted body (`None`/empty when Relay
/// is unavailable — a deterministic fallback body is used so the card still renders).
pub fn build_draft(intent: &Intent, model_text: Option<&str>) -> Draft {
    let topic = intent.topic.trim();
    let model_body = model_text.map(str::trim).filter(|s| !s.is_empty());

    let (title, body) = match intent.kind {
        ActionKind::Blog => {
            let title = if topic.is_empty() {
                "Untitled post".to_string()
            } else {
                crate::markdown::derive_title(topic, 80)
            };
            let body = model_body.map(str::to_string).unwrap_or_else(|| {
                let subject = if topic.is_empty() {
                    "your topic"
                } else {
                    topic
                };
                format!(
                    "Draft blog post about {subject}.\n\nAdd your content here before publishing."
                )
            });
            (title, body)
        }
        ActionKind::Schedule => {
            let title = if topic.is_empty() {
                "New event".to_string()
            } else {
                crate::markdown::derive_title(topic, 80)
            };
            let body = model_body
                .map(str::to_string)
                .unwrap_or_else(|| "Scheduled via Familiar.".to_string());
            (title, body)
        }
        ActionKind::Mail => {
            let title = if topic.is_empty() {
                "(no subject)".to_string()
            } else {
                crate::markdown::derive_title(topic, 120)
            };
            let body = model_body
                .map(str::to_string)
                .unwrap_or_else(|| "Hi,\n\n\n\nBest,\n".to_string());
            (title, body)
        }
    };

    Draft {
        kind: intent.kind,
        title,
        body,
        when: intent.when.trim().to_string(),
        recipient: intent.recipient.trim().to_string(),
    }
}

/// The sibling compose base URLs (from [`crate::config::Config`]). Trailing slashes are trimmed by
/// the config loader, so the paths below are appended cleanly.
#[derive(Clone, Debug)]
pub struct SiblingLinks<'a> {
    pub blog: &'a str,
    pub cal: &'a str,
    pub mail: &'a str,
}

/// Build the deep link to the sibling compose form with the draft prefilled via query params. The
/// user opens this THROUGH the gateway and commits in the real app — Familiar never POSTs to the
/// sibling itself. Every value is percent-encoded.
pub fn deep_link(links: &SiblingLinks, draft: &Draft) -> String {
    match draft.kind {
        ActionKind::Blog => format!(
            "{base}/new?title={title}&body={body}",
            base = links.blog,
            title = urlencode(&draft.title),
            body = urlencode(&draft.body),
        ),
        ActionKind::Schedule => format!(
            "{base}/new?title={title}&starts_at={when}&notes={notes}",
            base = links.cal,
            title = urlencode(&draft.title),
            when = urlencode(&draft.when),
            notes = urlencode(&draft.body),
        ),
        ActionKind::Mail => format!(
            "{base}/compose?to={to}&subject={subject}&body={body}",
            base = links.mail,
            to = urlencode(&draft.recipient),
            subject = urlencode(&draft.title),
            body = urlencode(&draft.body),
        ),
    }
}

/// The drafting prompt sent to Relay for the body (single-shot; a failure degrades to the
/// deterministic [`build_draft`] fallback).
pub fn draft_prompt(intent: &Intent) -> String {
    let topic = if intent.topic.trim().is_empty() {
        "(unspecified)"
    } else {
        intent.topic.trim()
    };
    match intent.kind {
        ActionKind::Blog => format!(
            "Write a concise, well-structured blog post in Markdown about: {topic}. \
             Respond with ONLY the post body — no title line, no preamble."
        ),
        ActionKind::Schedule => format!(
            "Write 1-3 short sentences of agenda notes for a calendar event about: {topic}. \
             Respond with only the notes."
        ),
        ActionKind::Mail => format!(
            "Draft a short, professional email body about: {topic}. \
             Respond with only the email body text — no subject line."
        ),
    }
}

// ---------------------------------------------------------------------------
// Parsing helpers (deterministic, pure)
// ---------------------------------------------------------------------------

/// Percent-encode a string for a URL query value (unreserved chars pass; everything else, incl.
/// spaces + non-ASCII bytes, is `%XX`-escaped). Byte-oriented, so UTF-8 is encoded correctly.
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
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

/// When `text` starts with the slash-command `cmd` (as a whole token — followed by end or
/// whitespace, case-insensitive), return the trimmed remainder; else `None`.
fn strip_cmd<'a>(text: &'a str, cmd: &str) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    if !lower.starts_with(&cmd.to_ascii_lowercase()) {
        return None;
    }
    let rest = &text[cmd.len()..];
    if rest.is_empty() {
        Some("")
    } else if rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None // e.g. "/blogger" must not match "/blog"
    }
}

/// Like [`strip_cmd`] but for a plain leading word (natural language, e.g. `schedule ...`).
fn strip_word<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let lower = text.to_ascii_lowercase();
    let w = word.to_ascii_lowercase();
    if !lower.starts_with(&w) {
        return None;
    }
    let rest = &text[word.len()..];
    if rest.starts_with(char::is_whitespace) {
        Some(rest.trim())
    } else {
        None
    }
}

/// Split `s` on the first `|` into `(left, right)`, both trimmed. No `|` → `(s, "")`.
fn split_pipe(s: &str) -> (&str, &str) {
    match s.split_once('|') {
        Some((l, r)) => (l.trim(), r.trim()),
        None => (s.trim(), ""),
    }
}

/// The first whitespace-delimited token of `s` (empty when `s` is blank).
fn first_token(s: &str) -> String {
    s.split_whitespace().next().unwrap_or("").to_string()
}

/// Return the trimmed remainder AFTER the first standalone occurrence of `word` (case-insensitive,
/// bounded by non-alphanumerics), with a leading article (`a`/`an`/`the`) stripped. `None` when the
/// word does not occur as a whole word or nothing follows it.
fn after_word(text: &str, word: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let w = word.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&w) {
        let start = from + rel;
        let end = start + w.len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            let tail = text[end..].trim();
            if tail.is_empty() {
                return None;
            }
            return Some(strip_article(tail));
        }
        from = end;
    }
    None
}

/// The remainder after the literal `phrase` (case-insensitive substring), article-stripped.
fn after_phrase(text: &str, phrase: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find(&phrase.to_ascii_lowercase())?;
    let tail = text[idx + phrase.len()..].trim();
    if tail.is_empty() {
        None
    } else {
        Some(strip_article(tail))
    }
}

/// Strip a leading English article (`a` / `an` / `the`) from `s`.
fn strip_article(s: &str) -> String {
    let mut it = s.splitn(2, char::is_whitespace);
    let first = it.next().unwrap_or("");
    if matches!(first.to_ascii_lowercase().as_str(), "a" | "an" | "the") {
        it.next().unwrap_or("").trim().to_string()
    } else {
        s.trim().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn links() -> SiblingLinks<'static> {
        SiblingLinks {
            blog: "https://blog.w33d.xyz",
            cal: "https://cal.w33d.xyz",
            mail: "https://mail.w33d.xyz",
        }
    }

    // --- routing: slash commands -------------------------------------------

    #[test]
    fn routes_blog_slash_command() {
        let i = route_intent("/blog the new gateway design").unwrap();
        assert_eq!(i.kind, ActionKind::Blog);
        assert_eq!(i.topic, "the new gateway design");
    }

    #[test]
    fn routes_schedule_slash_with_pipe() {
        let i = route_intent("/schedule tomorrow 3pm | Standup").unwrap();
        assert_eq!(i.kind, ActionKind::Schedule);
        assert_eq!(i.when, "tomorrow 3pm");
        assert_eq!(i.topic, "Standup");
    }

    #[test]
    fn routes_schedule_slash_without_pipe() {
        let i = route_intent("/schedule friday 09:00").unwrap();
        assert_eq!(i.kind, ActionKind::Schedule);
        assert_eq!(i.when, "friday 09:00");
        assert_eq!(i.topic, "friday 09:00");
    }

    #[test]
    fn routes_mail_and_reply_slash() {
        let i = route_intent("/mail alice@w33d.xyz | Q3 numbers").unwrap();
        assert_eq!(i.kind, ActionKind::Mail);
        assert_eq!(i.recipient, "alice@w33d.xyz");
        assert_eq!(i.topic, "Q3 numbers");

        let r = route_intent("/reply bob@w33d.xyz | Re: incident").unwrap();
        assert_eq!(r.kind, ActionKind::Mail);
        assert_eq!(r.recipient, "bob@w33d.xyz");
    }

    #[test]
    fn slash_command_needs_word_boundary() {
        // "/blogger ..." is NOT the /blog command.
        assert!(route_intent("/blogger about x").is_none());
        // Bare "/blog" with no topic still routes (empty topic).
        let i = route_intent("/blog").unwrap();
        assert_eq!(i.kind, ActionKind::Blog);
        assert_eq!(i.topic, "");
    }

    // --- routing: natural language -----------------------------------------

    #[test]
    fn routes_blog_natural_language() {
        // A leading article on the extracted topic is stripped.
        let i = route_intent("draft a blog post about the incident retro").unwrap();
        assert_eq!(i.kind, ActionKind::Blog);
        assert_eq!(i.topic, "incident retro");
    }

    #[test]
    fn routes_mail_natural_language() {
        let i = route_intent("draft a reply to alice@w33d.xyz about the outage").unwrap();
        assert_eq!(i.kind, ActionKind::Mail);
        assert_eq!(i.recipient, "alice@w33d.xyz");
        assert_eq!(i.topic, "outage");
    }

    #[test]
    fn routes_schedule_natural_language() {
        let i = route_intent("schedule a sync about the migration").unwrap();
        assert_eq!(i.kind, ActionKind::Schedule);
        assert_eq!(i.topic, "migration");
    }

    #[test]
    fn ordinary_chat_is_not_routed() {
        assert!(route_intent("what is the estate topology?").is_none());
        assert!(route_intent("tell me about relay").is_none());
        assert!(route_intent("").is_none());
        assert!(route_intent("   ").is_none());
    }

    // --- drafting -----------------------------------------------------------

    #[test]
    fn build_draft_uses_model_body_when_present() {
        let i = Intent::blog("gateway design");
        let d = build_draft(&i, Some("  # Post\n\nHello world  "));
        assert_eq!(d.title, "gateway design");
        assert_eq!(d.body, "# Post\n\nHello world");
    }

    #[test]
    fn build_draft_falls_back_when_model_absent() {
        let d = build_draft(&Intent::blog("relay internals"), None);
        assert!(d.body.contains("relay internals"));
        let empty = build_draft(&Intent::blog(""), Some("   "));
        assert_eq!(empty.title, "Untitled post");
        assert!(empty.body.contains("your topic"));
    }

    // --- link building ------------------------------------------------------

    #[test]
    fn deep_link_blog_encodes_query() {
        let d = build_draft(&Intent::blog("hi & bye"), Some("a b/c"));
        let link = deep_link(&links(), &d);
        assert!(link.starts_with("https://blog.w33d.xyz/new?title="));
        assert!(link.contains("title=hi%20%26%20bye"));
        assert!(link.contains("body=a%20b%2Fc"));
        // No raw space / ampersand-as-separator confusion survives in a value.
        assert!(!link.contains("hi & bye"));
    }

    #[test]
    fn deep_link_schedule_has_starts_at() {
        let i = Intent::schedule("2026-07-02 09:00", "Standup");
        let d = build_draft(&i, None);
        let link = deep_link(&links(), &d);
        assert!(link.starts_with("https://cal.w33d.xyz/new?title=Standup"));
        assert!(link.contains("starts_at=2026-07-02%2009%3A00"));
        assert!(link.contains("notes="));
    }

    #[test]
    fn deep_link_mail_has_to_subject_body() {
        let i = Intent::mail("alice@w33d.xyz", "Q3 numbers");
        let d = build_draft(&i, Some("Here they are."));
        let link = deep_link(&links(), &d);
        assert!(link.starts_with("https://mail.w33d.xyz/compose?to=alice%40w33d.xyz"));
        assert!(link.contains("subject=Q3%20numbers"));
        assert!(link.contains("body=Here%20they%20are."));
    }

    #[test]
    fn urlencode_escapes_non_ascii_and_reserved() {
        assert_eq!(urlencode("a b"), "a%20b");
        assert_eq!(urlencode("a&b=c"), "a%26b%3Dc");
        assert_eq!(urlencode("safe-._~"), "safe-._~");
    }

    #[test]
    fn kind_roundtrips() {
        for k in [ActionKind::Blog, ActionKind::Schedule, ActionKind::Mail] {
            assert_eq!(ActionKind::from_str(k.as_str()), Some(k));
        }
        assert_eq!(ActionKind::from_str("nope"), None);
    }
}
