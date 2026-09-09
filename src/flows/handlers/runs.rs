//! A single run's transcript (`GET /flows/run/{id}`): the input, the overall status/output, and each
//! step's INTERPOLATED prompt + the completion Relay returned.
//!
//! Mounted behind `auth=sso`. Ownership-scoped: a run is viewable only by the owner of its flow
//! (otherwise a 404, so run ids do not leak across users). Every field is HTML-escaped; a degraded
//! run renders normally with an amber status pill.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};

use crate::auth;
use crate::flows::handlers::{fmt_ts, page, status_badge, FlowError};
use crate::flows::model::{decode_transcript, StepResult};
use crate::handlers::{esc, locale_of, theme_of};
use crate::AppState;

/// `GET /flows/run/{id}` — render a run's full transcript.
pub async fn view(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, FlowError> {
    let who = auth::identity(&headers);

    let run = state
        .flows
        .get_run(&id)
        .await?
        .ok_or_else(|| FlowError::NotFound("no such run".to_string()))?;
    // The run is visible only to the owner of its flow.
    let flow = state.flows.get_flow(&run.flow_id).await?;
    let owned = flow
        .as_ref()
        .map(|f| f.created_by == who.subject)
        .unwrap_or(false);
    if !owned {
        return Err(FlowError::NotFound("no such run".to_string()));
    }
    let flow_name = flow.map(|f| f.name).unwrap_or_else(|| run.flow_id.clone());

    let results = decode_transcript(&run.transcript);
    let steps_html = render_steps(&results);

    let finished = if run.finished_at > 0 {
        fmt_ts(run.finished_at)
    } else {
        "—".to_string()
    };
    let output_html = if run.output.is_empty() {
        "<p class=\"muted\">No output produced.</p>".to_string()
    } else {
        format!("<pre class=\"run-step__text\">{}</pre>", esc(&run.output))
    };

    let body = format!(
        r##"<div class="console__head">
  <h1>Run {badge}</h1>
  <p class="sub">Flow <strong>{flow}</strong> · started {started} · finished {finished} · <code>{id}</code></p>
  <p><a href="/flows">← Back to flows</a></p>
</div>
<section class="card">
  <div class="card__head"><h2>Input</h2></div>
  <div class="card__body">{input}</div>
</section>
<section class="card">
  <div class="card__head"><h2>Final output</h2></div>
  <div class="card__body">{output}</div>
</section>
<section class="card">
  <div class="card__head"><h2>Transcript · {nsteps} steps</h2></div>
  <div class="card__body">{steps}</div>
</section>"##,
        badge = status_badge(&run.status),
        flow = esc(&flow_name),
        started = esc(&fmt_ts(run.created_at)),
        finished = esc(&finished),
        id = esc(&run.id),
        input = if run.input.is_empty() {
            "<p class=\"muted\">(empty input)</p>".to_string()
        } else {
            format!("<pre class=\"run-step__text\">{}</pre>", esc(&run.input))
        },
        output = output_html,
        nsteps = results.len(),
        steps = steps_html,
    );

    let locale = locale_of(&headers);
    let theme = theme_of(&headers);
    Ok(Html(page(
        "Run",
        Some(&who.email),
        locale,
        theme,
        &state.config.relay_model,
        &body,
    )).into_response())
}

/// Render each step: its name, an ok/error pill, the interpolated prompt, and the completion.
fn render_steps(results: &[StepResult]) -> String {
    if results.is_empty() {
        return "<p class=\"muted\">This run has no recorded steps.</p>".to_string();
    }
    results
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let pill = if s.ok {
                "<span class=\"state-badge state-badge--open\">ok</span>"
            } else {
                "<span class=\"state-badge state-badge--degraded\">error</span>"
            };
            format!(
                r##"<div class="run-step">
  <div class="run-step__head"><span class="run-step__idx">{n}</span><span class="run-step__name">{name}</span>{pill}</div>
  <div class="run-step__block">
    <div class="run-step__label">Prompt</div>
    <pre class="run-step__text">{prompt}</pre>
  </div>
  <div class="run-step__block">
    <div class="run-step__label">Completion</div>
    <pre class="run-step__text">{completion}</pre>
  </div>
</div>"##,
                n = i + 1,
                name = esc(&s.name),
                pill = pill,
                prompt = esc(&s.prompt),
                completion = esc(&s.completion),
            )
        })
        .collect::<Vec<_>>()
        .join("")
}
