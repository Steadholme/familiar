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
        assert!(!html.contains("<script>"), "raw script tag must not survive");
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
}
