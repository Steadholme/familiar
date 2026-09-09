//! The SSO console (`/flows`): flows list + create-flow editor + recent runs, and the two
//! state-changing form posts (`/api/flows`, `/api/flows/{id}/run`).
//!
//! Mounted behind the gateway `auth=sso` route — the identity is taken from the injected
//! `X-Auth-Subject` / `X-Auth-Email` (trusted; the surface is internal-only). Flows are scoped to
//! their owner: a user only ever sees and runs their own flows. Every POST is double-submit CSRF
//! protected, and `/api/flows/{id}/run` is additionally per-user rate limited.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::Form;
use serde::Deserialize;

use crate::audit::AuditEvent;
use crate::auth::{self, Identity};
use crate::flows::engine::{self, MAX_STEPS};
use crate::flows::handlers::{
    fmt_ts, html_with_csrf, page, redirect, short, status_badge, FlowError,
};
use crate::flows::model::{Flow, Run, STATUS_RUNNING};
use crate::flows::MAX_INPUT_CHARS;
use crate::handlers::{esc, locale_of, theme_of};
use crate::{new_id, now_secs, AppState};

// ===========================================================================
// GET /flows — console dashboard
// ===========================================================================

pub async fn index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let who = auth::identity(&headers);
    let csrf = auth::new_csrf_token();
    let locale = locale_of(&headers);
    let theme = theme_of(&headers);
    render(&state, &who, &csrf, locale, theme, Banner::None).await
}

// ===========================================================================
// POST /api/flows — create a flow
// ===========================================================================

#[derive(Debug, Deserialize)]
pub struct CreateForm {
    #[serde(default)]
    pub csrf_token: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub steps: String,
}

pub async fn create_flow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<CreateForm>,
) -> Result<Response, FlowError> {
    if !auth::csrf_ok(&headers, &form.csrf_token) {
        return Err(FlowError::BadRequest(
            "Your session token expired. Reload the page and submit again.".to_string(),
        ));
    }
    let who = auth::identity(&headers);
    let csrf = auth::new_csrf_token();
    let locale = locale_of(&headers);
    let theme = theme_of(&headers);

    let name = form.name.trim();
    if name.is_empty() {
        return Ok(render(
            &state,
            &who,
            &csrf,
            locale,
            theme,
            Banner::Error("Flow name cannot be empty."),
        )
        .await);
    }
    // Validate the step DSL up front so a flow can never be saved un-runnable.
    if let Err(e) = engine::parse_steps(&form.steps) {
        let msg = format!("Step DSL error: {e}");
        return Ok(render(&state, &who, &csrf, locale, theme, Banner::Error(&msg)).await);
    }

    let flow = Flow {
        id: new_id("flow"),
        name: name.chars().take(120).collect(),
        description: form.description.trim().chars().take(2000).collect(),
        steps: form.steps.trim().to_string(),
        created_by: who.subject.clone(),
        created_at: now_secs(),
    };
    state.flows.create_flow(&flow).await?;
    tracing::info!(owner = who.subject, flow = flow.id, "flow created");
    state.audit.emit(AuditEvent::notice(
        "cascade.flow_create",
        &who.email,
        &flow.id,
        "flow created",
    ));

    Ok(redirect("/flows"))
}

// ===========================================================================
// POST /api/flows/{id}/run — run a flow against an input
// ===========================================================================

#[derive(Debug, Deserialize)]
pub struct RunForm {
    #[serde(default)]
    pub csrf_token: String,
    #[serde(default)]
    pub input: String,
}

pub async fn run_flow(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<RunForm>,
) -> Result<Response, FlowError> {
    if !auth::csrf_ok(&headers, &form.csrf_token) {
        return Err(FlowError::BadRequest(
            "Your session token expired. Reload the page and try again.".to_string(),
        ));
    }
    let who = auth::identity(&headers);

    // Per-user light rate cap on runs (each run can fan out up to MAX_STEPS Relay calls).
    if !state.rate.allow(&who.subject) {
        state.audit.emit(AuditEvent::warning(
            "cascade.rate_limited",
            &who.email,
            &id,
            "per-user run bucket empty",
        ));
        return Err(FlowError::RateLimited(
            "You are running flows too quickly. Wait a moment and retry.".to_string(),
        ));
    }

    // Ownership-scoped: a user can only run their own flow.
    let flow = state
        .flows
        .get_flow(&id)
        .await?
        .filter(|f| f.created_by == who.subject)
        .ok_or_else(|| FlowError::NotFound("no such flow".to_string()))?;

    let steps = engine::parse_steps(&flow.steps)
        .map_err(|e| FlowError::BadRequest(format!("flow has invalid steps: {e}")))?;

    let input: String = form.input.trim().chars().take(MAX_INPUT_CHARS).collect();

    // Record the run as `running` before execution, then finalize it (matches the runs schema's
    // status/finished_at lifecycle).
    let run_id = new_id("run");
    let now = now_secs();
    state
        .flows
        .create_run(&Run {
            id: run_id.clone(),
            flow_id: flow.id.clone(),
            status: STATUS_RUNNING.to_string(),
            input: input.clone(),
            output: String::new(),
            transcript: String::new(),
            created_at: now,
            finished_at: 0,
        })
        .await?;

    // Execute the chain. Relay failures are captured as a `degraded` run — never a 500.
    let outcome = engine::run_flow(&state.http, &state.config, &steps, &input).await;
    let transcript = serde_json::to_string(&outcome.results).unwrap_or_else(|_| "[]".to_string());
    state
        .flows
        .finish_run(
            &run_id,
            outcome.status,
            &outcome.output,
            &transcript,
            now_secs(),
        )
        .await?;

    tracing::info!(
        run = run_id,
        flow = flow.id,
        status = outcome.status,
        "flow run finished"
    );
    let severity_event = if outcome.status == crate::flows::model::STATUS_DEGRADED {
        AuditEvent::warning
    } else {
        AuditEvent::info
    };
    state.audit.emit(severity_event(
        "cascade.run",
        &who.email,
        &flow.id,
        &format!("steps={} status={}", steps.len(), outcome.status),
    ));

    Ok(redirect(&format!("/flows/run/{run_id}")))
}

// ===========================================================================
// Rendering
// ===========================================================================

/// What (if anything) to surface in the banner above the dashboard after a POST.
enum Banner<'a> {
    None,
    Error(&'a str),
}

/// Render the dashboard (optionally with an error banner).
async fn render(
    state: &AppState,
    who: &Identity,
    csrf: &str,
    locale: odyssey::Locale,
    theme: &str,
    banner: Banner<'_>,
) -> Response {
    let status = match banner {
        Banner::Error(_) => StatusCode::BAD_REQUEST,
        Banner::None => StatusCode::OK,
    };
    let body = build_dashboard(state, who, csrf, &banner).await;
    html_with_csrf(
        status,
        page(
            "Flows",
            Some(&who.email),
            locale,
            theme,
            &state.config.relay_model,
            &body,
        ),
        csrf,
    )
}

async fn build_dashboard(
    state: &AppState,
    who: &Identity,
    csrf: &str,
    banner: &Banner<'_>,
) -> String {
    let flows = state
        .flows
        .list_flows(&who.subject)
        .await
        .unwrap_or_default();
    let runs = state
        .flows
        .list_runs(&who.subject)
        .await
        .unwrap_or_default();

    let banner_html = match banner {
        Banner::None => String::new(),
        Banner::Error(msg) => {
            format!(
                "<div class=\"alert alert-danger\" role=\"alert\">{}</div>",
                esc(msg)
            )
        }
    };
    let editor = render_editor(csrf);
    let flow_list = render_flows(&flows, csrf);
    let run_list = render_runs(&runs, &flows);

    // The four counters the design puts above the console. A failed run is the one number worth
    // finding without opening the table, so it carries its own colour.
    let succeeded = runs.iter().filter(|r| r.status == "succeeded").count();
    let failed = runs.iter().filter(|r| r.status == "failed").count();

    format!(
        r##"<div class="console__head">
  <h1>Flows</h1>
</div>
{banner}
<div class="stat-grid">
  <div class="stat"><div class="stat__num">{flow_count}</div><div class="stat__label">Flows</div></div>
  <div class="stat"><div class="stat__num">{run_count}</div><div class="stat__label">Runs</div></div>
  <div class="stat"><div class="stat__num stat--ok">{succeeded}</div><div class="stat__label">Succeeded</div></div>
  <div class="stat"><div class="stat__num stat--down">{failed}</div><div class="stat__label">Failed</div></div>
</div>
<section class="card">
  <div class="card__head"><h2>New flow</h2></div>
  <div class="card__body">{editor}</div>
</section>
<div class="familiar-layout">
  <section class="card">
    <div class="card__head"><h2>Your flows</h2></div>
    <div class="card__body">{flow_list}</div>
  </section>
  <section class="card">
    <div class="card__head"><h2>Recent runs</h2></div>
    <div class="card__body--list">{run_list}</div>
  </section>
</div>"##,
        banner = banner_html,
        flow_count = flows.len(),
        run_count = runs.len(),
        succeeded = succeeded,
        failed = failed,
        editor = editor,
        flow_list = flow_list,
        run_list = run_list,
    )
}

/// The create-flow form (name + description + steps DSL textarea).
fn render_editor(csrf: &str) -> String {
    format!(
        r##"<form method="post" action="/api/flows">
  <input type="hidden" name="csrf_token" value="{csrf}">
  <div class="field">
    <label for="name">Name</label>
    <input type="text" id="name" name="name" maxlength="120" placeholder="e.g. blurb-then-critique" autocomplete="off" required>
  </div>
  <div class="field">
    <label for="description">Description</label>
    <input type="text" id="description" name="description" maxlength="2000" placeholder="What this flow does (optional)" autocomplete="off">
  </div>
  <div class="field">
    <label for="steps">Steps — one <code>name: prompt</code> per line (max {max} steps)</label>
    <textarea id="steps" name="steps" rows="7" spellcheck="false" placeholder="draft: Write a short blurb about {{{{input}}}}&#10;critique: List 3 weaknesses of this blurb: {{{{draft}}}}&#10;final: Rewrite the blurb fixing these. Blurb: {{{{draft}}}} Weaknesses: {{{{critique}}}}" required></textarea>
    <p class="field__hint">Reference the run input as <code>{{{{input}}}}</code> and any earlier step by its name, e.g. <code>{{{{draft}}}}</code>. Steps run top-to-bottom.</p>
  </div>
  <div class="actions"><button class="btn btn-primary" type="submit">Save flow</button></div>
</form>"##,
        csrf = esc(csrf),
        max = MAX_STEPS,
    )
}

/// The owner's flows: each with its step DSL and a run form.
fn render_flows(flows: &[Flow], csrf: &str) -> String {
    if flows.is_empty() {
        return "<p class=\"muted\">No flows yet. Define one above to get started.</p>".to_string();
    }
    flows
        .iter()
        .map(|f| {
            let desc = if f.description.is_empty() {
                String::new()
            } else {
                format!("<p class=\"flow-card__desc\">{}</p>", esc(&f.description))
            };
            format!(
                r##"<article class="flow-card">
  <div class="flow-card__head">
    <span class="flow-card__name">{name}</span>
    <span class="flow-card__meta"><code>{id}</code> · {created}</span>
  </div>
  {desc}
  <pre class="flow-card__steps">{steps}</pre>
  <form class="run-form" method="post" action="/api/flows/{id}/run">
    <input type="hidden" name="csrf_token" value="{csrf}">
    <textarea name="input" rows="2" spellcheck="false" placeholder="Run input → {{{{input}}}}"></textarea>
    <div class="actions"><button class="btn btn-primary btn-sm" type="submit">Run flow</button></div>
  </form>
</article>"##,
                name = esc(&f.name),
                id = esc(&f.id),
                created = esc(&fmt_ts(f.created_at)),
                desc = desc,
                steps = esc(&f.steps),
                csrf = esc(csrf),
            )
        })
        .collect::<Vec<_>>()
        .join("")
}

/// Recent runs across the owner's flows (newest-first), linking to each transcript.
fn render_runs(runs: &[Run], flows: &[Flow]) -> String {
    if runs.is_empty() {
        return "<div class=\"log-empty\">No runs yet. Run a flow and its transcript will appear here.</div>".to_string();
    }
    let rows = runs
        .iter()
        .map(|r| {
            let flow_name = flows
                .iter()
                .find(|f| f.id == r.flow_id)
                .map(|f| f.name.clone())
                .unwrap_or_else(|| r.flow_id.clone());
            format!(
                r##"<tr>
  <td class="log__when">{when}</td>
  <td class="log__model"><a href="/flows/run/{id}">{flow}</a></td>
  <td>{badge}</td>
  <td class="log__hash"><code>{rid}</code></td>
</tr>"##,
                when = esc(&fmt_ts(r.created_at)),
                id = esc(&r.id),
                flow = esc(&flow_name),
                badge = status_badge(&r.status),
                rid = esc(&short(&r.id, 12)),
            )
        })
        .collect::<Vec<_>>()
        .join("");
    format!(
        r##"<table class="log-table">
  <thead><tr><th>Time</th><th>Flow</th><th>Status</th><th>Run</th></tr></thead>
  <tbody>{rows}</tbody>
</table>"##,
        rows = rows,
    )
}
