//! The flow engine: parse the step DSL, interpolate `{{variable}}` references, run the chain.
//!
//! A flow's `steps` field is a tiny text DSL — one step per line:
//!
//! ```text
//! draft:    Write a short product blurb about {{input}}.
//! critique: List three weaknesses of this blurb: {{draft}}
//! final:    Rewrite the blurb fixing these weaknesses.\nBlurb: {{draft}}\nWeaknesses: {{critique}}
//! ```
//!
//! Each line is `name: prompt`. The prompt may reference `{{input}}` (the run input) or
//! `{{priorStepName}}` (an earlier step's completion) via `{{double-brace}}` interpolation. Steps
//! run SEQUENTIALLY in declared order (a simple linear topology where each step may read any prior
//! result); the bound is [`MAX_STEPS`]. Unknown `{{names}}` interpolate to the empty string so a
//! flow never wedges on a typo.
//!
//! Running a step calls [`crate::relay::complete_prompt`]. A step whose Relay call errors is recorded
//! with `ok = false` and an empty variable value, and the whole run is marked `degraded` — never
//! 500'd.

use std::collections::{HashMap, HashSet};

use crate::config::Config;
use crate::flows::model::{StepResult, STATUS_DEGRADED, STATUS_DONE};
use crate::relay;

/// Maximum number of steps a flow may declare (a bounded chain — not a hypothetical to grow now).
pub const MAX_STEPS: usize = 10;

/// One parsed step: a `name` and its raw prompt template (pre-interpolation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub prompt: String,
}

/// The outcome of running a flow: the overall `status`, the final `output`, and the full per-step
/// transcript.
#[derive(Clone, Debug)]
pub struct RunOutcome {
    pub status: &'static str,
    pub output: String,
    pub results: Vec<StepResult>,
}

/// Parse the step DSL into an ordered list of [`Step`]s, validating structure.
///
/// Blank lines and `#` comment lines are skipped. Each remaining line must be `name: prompt`, with a
/// non-empty `name` of `[A-Za-z0-9_-]`, a non-empty prompt, no duplicate names, and `input` reserved
/// for the run input. Errors when there are zero steps or more than [`MAX_STEPS`].
pub fn parse_steps(dsl: &str) -> Result<Vec<Step>, String> {
    let mut steps = Vec::new();
    let mut seen = HashSet::new();

    for (idx, raw) in dsl.lines().enumerate() {
        let lineno = idx + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, prompt) = line
            .split_once(':')
            .ok_or_else(|| format!("line {lineno}: expected `name: prompt`"))?;
        let name = name.trim();
        let prompt = prompt.trim();

        if name.is_empty() {
            return Err(format!("line {lineno}: step name is empty"));
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "line {lineno}: step name `{name}` may use only letters, digits, `_` and `-`"
            ));
        }
        if name == "input" {
            return Err(format!(
                "line {lineno}: `input` is reserved for the run input"
            ));
        }
        if prompt.is_empty() {
            return Err(format!("line {lineno}: prompt for `{name}` is empty"));
        }
        if !seen.insert(name.to_string()) {
            return Err(format!("line {lineno}: duplicate step name `{name}`"));
        }

        steps.push(Step {
            name: name.to_string(),
            prompt: prompt.to_string(),
        });
        if steps.len() > MAX_STEPS {
            return Err(format!("too many steps (max {MAX_STEPS})"));
        }
    }

    if steps.is_empty() {
        return Err("no steps defined — write one `name: prompt` per line".to_string());
    }
    Ok(steps)
}

/// Substitute every `{{name}}` reference in `template` with `vars[name]` (unknown names -> empty).
/// An unterminated `{{` is emitted literally.
pub fn interpolate(template: &str, vars: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let name = after[..end].trim();
                out.push_str(vars.get(name).map(String::as_str).unwrap_or(""));
                rest = &after[end + 2..];
            }
            None => {
                // No closing braces — emit the literal `{{` and stop scanning.
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Run a parsed flow against `input`: interpolate each step's prompt from the accumulated variables,
/// call Relay, capture the completion, and feed it forward. Returns the overall outcome.
///
/// A step whose Relay call fails is recorded `ok = false` (its variable becomes empty) and the run
/// ends `degraded`; otherwise `done`. The run is ALWAYS produced — Relay failures never propagate as
/// an error here.
pub async fn run_flow(
    client: &reqwest::Client,
    cfg: &Config,
    steps: &[Step],
    input: &str,
) -> RunOutcome {
    let mut vars: HashMap<String, String> = HashMap::new();
    vars.insert("input".to_string(), input.to_string());

    let mut results = Vec::with_capacity(steps.len());
    let mut degraded = false;
    let mut output = String::new();

    for step in steps {
        let prompt = interpolate(&step.prompt, &vars);
        let (completion, ok) = match relay::complete_prompt(client, cfg, &prompt).await {
            Ok(text) => (text, true),
            Err(e) => {
                degraded = true;
                (format!("[relay error: {e}]"), false)
            }
        };
        // Only a successful step contributes a usable variable / overall output.
        vars.insert(
            step.name.clone(),
            if ok {
                completion.clone()
            } else {
                String::new()
            },
        );
        if ok {
            output = completion.clone();
        }
        results.push(StepResult {
            name: step.name.clone(),
            prompt,
            completion,
            ok,
        });
    }

    RunOutcome {
        status: if degraded {
            STATUS_DEGRADED
        } else {
            STATUS_DONE
        },
        output,
        results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_steps_skipping_blanks_and_comments() {
        let dsl = "\n# a comment\ndraft: Write about {{input}}\ncritique: Critique {{draft}}\n";
        let steps = parse_steps(dsl).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].name, "draft");
        assert_eq!(steps[0].prompt, "Write about {{input}}");
        assert_eq!(steps[1].name, "critique");
    }

    #[test]
    fn rejects_bad_dsl() {
        assert!(parse_steps("").is_err());
        assert!(parse_steps("# only a comment").is_err());
        assert!(parse_steps("no colon here").is_err());
        assert!(parse_steps(": empty name").is_err());
        assert!(parse_steps("name:").is_err());
        assert!(parse_steps("bad name: x").is_err());
        assert!(parse_steps("input: reserved").is_err());
        assert!(parse_steps("a: x\na: y").is_err());
    }

    #[test]
    fn rejects_too_many_steps() {
        let dsl: String = (0..MAX_STEPS + 1)
            .map(|i| format!("s{i}: do {{{{input}}}}\n"))
            .collect();
        assert!(parse_steps(&dsl).is_err());
    }

    #[test]
    fn interpolates_known_and_unknown() {
        let mut vars = HashMap::new();
        vars.insert("input".to_string(), "cats".to_string());
        vars.insert("draft".to_string(), "a poem".to_string());
        assert_eq!(
            interpolate(
                "Topic {{input}}, draft: {{ draft }}, missing: {{nope}}.",
                &vars
            ),
            "Topic cats, draft: a poem, missing: ."
        );
        // Unterminated braces are emitted literally.
        assert_eq!(interpolate("open {{ braces", &vars), "open {{ braces");
    }
}
