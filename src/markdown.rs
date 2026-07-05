//! Markdown rendering for the assistant reply + a plain-text title helper.
//!
//! SECURITY: rendering is SANITIZED at the event level so no raw HTML / `javascript:` survives
//! into the page (defense against injection, since the assistant reply is model-supplied text and
//! a model can be steered to emit hostile markup). Raw block + inline HTML events are converted to
//! escaped TEXT (so `<script>` renders as literal characters, never a live tag), and link/image
//! destination URLs are scheme-allowlisted (http/https/mailto/tel + relative); anything else (e.g.
//! `javascript:`) is rewritten to `#`. Everything else pulldown-cmark emits is a known, safe tag
//! set. This is the exact sanitizer inkwell uses for author markdown.

use pulldown_cmark::{html, CowStr, Event, Options, Parser, Tag};

/// Render sanitized HTML from markdown `src` for the assistant bubble.
pub fn render_html(src: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_FOOTNOTES);

    let parser = Parser::new_ext(src, options).map(sanitize_event);
    let mut out = String::new();
    html::push_html(&mut out, parser);
    out
}

/// Neutralize the only two event classes that can carry an injection payload.
fn sanitize_event(event: Event<'_>) -> Event<'_> {
    match event {
        // Raw HTML -> escaped text (push_html escapes Text via escape_html).
        Event::Html(h) => Event::Text(h),
        Event::InlineHtml(h) => Event::Text(h),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: sanitize_url(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: sanitize_url(dest_url),
            title,
            id,
        }),
        other => other,
    }
}

/// Allow http/https/mailto/tel and relative URLs; rewrite any other scheme (javascript:, data:,
/// vbscript:, …) to a harmless `#`.
fn sanitize_url(url: CowStr<'_>) -> CowStr<'_> {
    if is_safe_url(&url) {
        url
    } else {
        CowStr::Borrowed("#")
    }
}

fn is_safe_url(url: &str) -> bool {
    // Strip whitespace + control chars first, so `java\tscript:` can't slip past the scheme check.
    let cleaned: String = url
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_ascii_control())
        .collect::<String>()
        .to_ascii_lowercase();

    match cleaned.find(':') {
        Some(idx) => {
            let scheme = &cleaned[..idx];
            let is_scheme = !scheme.is_empty()
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'));
            if is_scheme {
                matches!(scheme, "http" | "https" | "mailto" | "tel")
            } else {
                true // relative path / fragment
            }
        }
        None => true, // no scheme -> relative
    }
}

/// Derive a short, single-line plain-text title from the first user message. Collapses whitespace
/// and caps at `max` chars (appending `…` when truncated). Falls back to `"New chat"` when empty.
/// Used by the rename path, where the WHOLE typed title (up to the char cap) is kept.
pub fn derive_title(src: &str, max: usize) -> String {
    let collapsed = src.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "New chat".to_string();
    }
    if collapsed.chars().count() > max {
        let head: String = collapsed.chars().take(max).collect();
        format!("{}…", head.trim_end())
    } else {
        collapsed
    }
}

/// Auto-title a new conversation from its first user message: the first `max_words` whitespace-
/// collapsed words, further capped at `max_chars` for safety, with a trailing `…` whenever anything
/// was dropped. Falls back to `"New chat"` when the message is empty/whitespace. This is the
/// ChatGPT/Claude-style "name the chat from what you first asked" behavior.
pub fn derive_auto_title(src: &str, max_words: usize, max_chars: usize) -> String {
    let words: Vec<&str> = src.split_whitespace().collect();
    if words.is_empty() {
        return "New chat".to_string();
    }
    let dropped_words = words.len() > max_words;
    let mut title = words[..words.len().min(max_words)].join(" ");
    let mut truncated = dropped_words;
    if title.chars().count() > max_chars {
        title = title
            .chars()
            .take(max_chars)
            .collect::<String>()
            .trim_end()
            .to_string();
        truncated = true;
    }
    if truncated {
        format!("{title}…")
    } else {
        title
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_basic_markdown() {
        let html = render_html("# Title\n\nHello **world**.");
        assert!(html.contains("<h1>Title</h1>"));
        assert!(html.contains("<strong>world</strong>"));
    }

    #[test]
    fn escapes_raw_html_script() {
        let html = render_html("ok <script>alert(1)</script> done");
        assert!(
            !html.contains("<script>"),
            "raw script tag must not survive"
        );
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn neutralizes_javascript_link() {
        let html = render_html("[click](javascript:alert(1))");
        assert!(!html.contains("javascript:"), "js scheme link neutralized");
        assert!(html.contains("href=\"#\""));
    }

    #[test]
    fn keeps_safe_and_relative_links() {
        let html = render_html("[a](https://example.com) [b](/local) [c](#frag)");
        assert!(html.contains("href=\"https://example.com\""));
        assert!(html.contains("href=\"/local\""));
        assert!(html.contains("href=\"#frag\""));
    }

    #[test]
    fn derive_title_collapses_and_truncates() {
        assert_eq!(derive_title("  hello   world  ", 60), "hello world");
        assert_eq!(derive_title("", 60), "New chat");
        let long = "a".repeat(100);
        let t = derive_title(&long, 20);
        assert!(t.ends_with('…'));
        assert!(t.chars().count() <= 21);
    }

    #[test]
    fn derive_auto_title_keeps_first_words() {
        // Fewer than the word cap: kept verbatim, no ellipsis.
        assert_eq!(
            derive_auto_title("  How do I   restart  ", 6, 60),
            "How do I restart"
        );
        // More than the word cap: first N words + ellipsis.
        assert_eq!(
            derive_auto_title("please explain the estate topology to me in detail", 6, 60),
            "please explain the estate topology to…"
        );
        // Empty/whitespace falls back to the default title.
        assert_eq!(derive_auto_title("   ", 6, 60), "New chat");
        // The char cap still applies even under the word cap (one very long word).
        let t = derive_auto_title(&"x".repeat(200), 6, 20);
        assert!(t.ends_with('…'));
        assert!(t.chars().count() <= 21);
    }
}
