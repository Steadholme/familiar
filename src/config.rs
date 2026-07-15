//! Server configuration, env-driven with working dev defaults.
//!
//! Every value keeps its dev default when the corresponding env var is unset/empty, so the
//! in-memory dev path boots with NO configuration and NO database — exactly like inkwell/relay.
//! Production overrides each via the environment. The Relay bearer key and the audit ingest token
//! are resolved here but NEVER logged in plaintext.

/// Default listen address (all interfaces, internal-only port 9200).
pub const DEFAULT_BIND_ADDR: &str = "0.0.0.0:9200";

/// Public base URL of this console (used by the `/flows` route group for absolute links / hints).
pub const DEFAULT_PUBLIC_BASE_URL: &str = "https://ami.w33d.xyz";

/// Default Relay BASE URL (the in-network sovereign gateway). The chat-completions path is appended
/// by `relay::relay_endpoint`, which also tolerates a full-endpoint value for backward compatibility.
pub const DEFAULT_RELAY_URL: &str = "http://relay:9080";

/// Default sibling compose base URLs the action deep-links point at (public, gateway-fronted). The
/// action tools NEVER POST to these; they build a prefilled compose link the user opens themselves.
pub const DEFAULT_BLOG_BASE_URL: &str = "https://blog.w33d.xyz";
pub const DEFAULT_CAL_BASE_URL: &str = "https://cal.w33d.xyz";
pub const DEFAULT_MAIL_BASE_URL: &str = "https://mail.w33d.xyz";

/// Default model name to request from Relay. With no upstream configured Relay serves its
/// deterministic `relay-stub`, so this default keeps the whole estate functional offline.
pub const DEFAULT_RELAY_MODEL: &str = "relay-stub";

/// Hard cap on how many conversations the sidebar renders for a user.
pub const CONV_LIST_LIMIT: usize = 100;
/// Hard cap on how many messages a single thread loads (and how much history is sent to Relay).
pub const MSG_LIST_LIMIT: usize = 500;
/// Max length of an auto-derived conversation title (from the first user message).
pub const TITLE_MAX_CHARS: usize = 60;
/// Number of leading words the auto-title keeps from the first user message.
pub const TITLE_MAX_WORDS: usize = 6;
/// Hard cap on how many proposed actions a single thread loads.
pub const ACTION_LIST_LIMIT: usize = 100;
/// Hard cap on a per-conversation system prompt (persona) length, in chars.
pub const SYSTEM_PROMPT_MAX_CHARS: usize = 2000;
/// Hard cap on a per-conversation lightweight reference block, in chars.
pub const KNOWLEDGE_MAX_CHARS: usize = 8000;
/// Hard cap on how many prompt templates a user sees.
pub const PROMPT_LIST_LIMIT: usize = 100;
/// Max length of a saved prompt title.
pub const PROMPT_TITLE_MAX_CHARS: usize = 80;
/// Hard cap on a saved prompt body, in chars.
pub const PROMPT_BODY_MAX_CHARS: usize = 8000;

/// Preset personas the user can apply to a conversation with one click: `(id, label, prompt)`. The
/// `id` is the stable value posted to the customize endpoint; the handler looks the prompt up here
/// so the client never supplies preset text directly. A free-text "Customize" field still allows an
/// arbitrary persona.
pub const PERSONA_PRESETS: &[(&str, &str, &str)] = &[
    (
        "concise",
        "Concise",
        "Answer as briefly as possible. Lead with the direct answer in one or two sentences, use \
         short bullet points only when they genuinely help, and omit preamble, caveats, and \
         restating the question.",
    ),
    (
        "code_reviewer",
        "Code reviewer",
        "Act as a meticulous senior code reviewer. Point out correctness bugs, security issues, \
         edge cases, and unclear naming first; suggest concrete improvements with short code \
         snippets; and call out anything you are unsure about rather than guessing.",
    ),
    (
        "eli5",
        "Explain like I'm 5",
        "Explain everything in plain, simple language a curious beginner can follow. Avoid jargon, \
         use short sentences and everyday analogies, and define any unavoidable technical term the \
         first time it appears.",
    ),
];

/// Look up a preset persona's prompt text by its stable `id`.
pub fn persona_preset(id: &str) -> Option<&'static str> {
    PERSONA_PRESETS
        .iter()
        .find(|(pid, _, _)| *pid == id)
        .map(|(_, _, prompt)| *prompt)
}

/// Default per-user rate-limit bucket capacity (burst) and refill rate (asks/second). A LIGHT cap
/// — a conversational surface, not a batch API.
pub const DEFAULT_RATE_CAPACITY: f64 = 12.0;
pub const DEFAULT_RATE_REFILL_PER_SEC: f64 = 0.2;

/// The concise Steadholme operator-assistant persona prepended to every conversation sent to Relay.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are Familiar, the resident AI assistant for the \
Steadholme sovereign infrastructure estate. You help operators run, reason about, and troubleshoot \
the estate's internal services. Be concise, accurate, and security-aware; prefer plain answers \
over speculation, and when you are unsure say so rather than inventing details. You run over a \
sovereign, self-hosted model gateway — never claim to be any external provider's product. \
Retrieval over estate content belongs to Grimoire; you are the conversational surface.";

/// Runtime configuration. Cheap to clone; shared read-only behind `Arc`.
#[derive(Clone, Debug)]
pub struct Config {
    /// Listen address (`BIND_ADDR`).
    pub bind_addr: String,
    /// Public base URL of this console (`PUBLIC_BASE_URL`). Used by the `/flows` route group for
    /// absolute links / hints.
    pub public_base_url: String,
    /// Relay chat-completions endpoint (`RELAY_URL`).
    pub relay_url: String,
    /// Bearer key sent to Relay (`FAMILIAR_RELAY_KEY`). Empty string when unset.
    pub relay_key: String,
    /// Model name requested from Relay (`RELAY_MODEL`).
    pub relay_model: String,
    /// The system-prompt persona (`FAMILIAR_SYSTEM_PROMPT` overrides the default).
    pub system_prompt: String,
    /// Per-user token-bucket capacity (`FAMILIAR_RATE_CAPACITY`).
    pub rate_capacity: f64,
    /// Per-user token-bucket refill rate, asks/second (`FAMILIAR_RATE_REFILL_PER_SEC`).
    pub rate_refill_per_sec: f64,
    /// Blog (inkwell) compose base URL for action deep-links (`BLOG_BASE_URL`).
    pub blog_base_url: String,
    /// Calendar (almanac) compose base URL for action deep-links (`CAL_BASE_URL`).
    pub cal_base_url: String,
    /// Mail (corvid) compose base URL for action deep-links (`MAIL_BASE_URL`).
    pub mail_base_url: String,
}

impl Config {
    /// Default development configuration (in-memory friendly, no database).
    pub fn dev() -> Self {
        Config {
            bind_addr: DEFAULT_BIND_ADDR.to_string(),
            public_base_url: DEFAULT_PUBLIC_BASE_URL.to_string(),
            relay_url: DEFAULT_RELAY_URL.to_string(),
            relay_key: String::new(),
            relay_model: DEFAULT_RELAY_MODEL.to_string(),
            system_prompt: DEFAULT_SYSTEM_PROMPT.to_string(),
            rate_capacity: DEFAULT_RATE_CAPACITY,
            rate_refill_per_sec: DEFAULT_RATE_REFILL_PER_SEC,
            blog_base_url: DEFAULT_BLOG_BASE_URL.to_string(),
            cal_base_url: DEFAULT_CAL_BASE_URL.to_string(),
            mail_base_url: DEFAULT_MAIL_BASE_URL.to_string(),
        }
    }

    /// Configuration with the dev defaults overridden by environment variables.
    pub fn from_env() -> Self {
        let mut config = Config::dev();
        if let Some(v) = env_nonempty("BIND_ADDR") {
            config.bind_addr = v;
        }
        if let Some(v) = env_nonempty("PUBLIC_BASE_URL") {
            config.public_base_url = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("RELAY_URL").or_else(|| env_nonempty("FAMILIAR_RELAY_URL")) {
            config.relay_url = v;
        }
        if let Some(v) = env_nonempty("FAMILIAR_RELAY_KEY") {
            config.relay_key = v;
        }
        if let Some(v) =
            env_nonempty("RELAY_MODEL").or_else(|| env_nonempty("FAMILIAR_RELAY_MODEL"))
        {
            config.relay_model = v;
        }
        if let Some(v) = env_nonempty("FAMILIAR_SYSTEM_PROMPT") {
            config.system_prompt = v;
        }
        if let Some(v) = env_nonempty("FAMILIAR_RATE_CAPACITY").and_then(|v| v.parse::<f64>().ok())
        {
            if v > 0.0 {
                config.rate_capacity = v;
            }
        }
        if let Some(v) =
            env_nonempty("FAMILIAR_RATE_REFILL_PER_SEC").and_then(|v| v.parse::<f64>().ok())
        {
            if v > 0.0 {
                config.rate_refill_per_sec = v;
            }
        }
        // Sibling compose bases: trailing slashes trimmed so the appended `/new`/`/compose` paths
        // stay clean.
        if let Some(v) = env_nonempty("BLOG_BASE_URL") {
            config.blog_base_url = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("CAL_BASE_URL") {
            config.cal_base_url = v.trim_end_matches('/').to_string();
        }
        if let Some(v) = env_nonempty("MAIL_BASE_URL") {
            config.mail_base_url = v.trim_end_matches('/').to_string();
        }
        config
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::dev()
    }
}

/// Read an env var, returning `None` when unset OR empty (empty never clobbers a default).
pub fn env_nonempty(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_defaults_are_offline_friendly() {
        let c = Config::dev();
        assert_eq!(c.bind_addr, DEFAULT_BIND_ADDR);
        assert_eq!(c.relay_url, DEFAULT_RELAY_URL);
        assert!(c.relay_key.is_empty());
        assert!(c.system_prompt.contains("Familiar"));
        assert!(c.rate_capacity > 0.0);
    }
}
