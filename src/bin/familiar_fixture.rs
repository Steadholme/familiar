//! Synthetic Familiar server for local UI review — in-memory store, no Relay, no egress.
//!
//! Seeds two conversations of clearly synthetic turns (including a code block and a proposed
//! action) so the chat, controls, prompts and flows surfaces render exactly as the real handlers
//! build them. Never used by the service: `main.rs` remains the only production entry point.

use std::net::SocketAddr;

use familiar::store::{Conversation, Message, ProposedAction};
use familiar::{app, build_dev_state, new_id, now_secs, AppState};

const LISTEN_ADDR: &str = "127.0.0.1:9135";
const USER: &str = "u_admin";

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let state = build_dev_state();
    if std::env::var("FAMILIAR_FIXTURE").as_deref() != Ok("empty") {
        seed(&state).await;
    }

    let addr: SocketAddr = LISTEN_ADDR.parse().expect("fixed fixture address is valid");
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|error| panic!("failed to bind fixture server at {addr}: {error}"));

    tracing::info!(%addr, "Familiar synthetic fixture listening");
    axum::serve(listener, app(state))
        .await
        .expect("fixture server");
}

async fn seed(state: &AppState) {
    let now = now_secs();

    let pinned = Conversation {
        id: new_id("c"),
        user_sub: USER.to_string(),
        title: "Rollback tag for the Skiff deploy".to_string(),
        pinned: true,
        system_prompt: "Answer in short paragraphs. Prefer runbook steps.".to_string(),
        knowledge: "The deploy window opens 10:30 UTC+8 on Tuesdays.".to_string(),
        created_at: now - 86_400,
        updated_at: now - 3_600,
    };
    let recent = Conversation {
        id: new_id("c"),
        user_sub: USER.to_string(),
        title: "Quarter close checklist".to_string(),
        pinned: false,
        system_prompt: String::new(),
        knowledge: String::new(),
        created_at: now - 260_000,
        updated_at: now - 90_000,
    };
    for conv in [&pinned, &recent] {
        state
            .store
            .create_conversation(conv)
            .await
            .expect("in-memory seed never fails");
    }

    let turns: [(&str, &str, i64); 4] = [
        (
            "user",
            "How do we roll back a Skiff deploy once the window has closed?",
            3_600,
        ),
        (
            "assistant",
            "Retag the previous digest in Cellar, then redeploy from the console. Skiff refuses a \
             deploy without a tagged rollback, so the tag has to exist before the window opens.\n\n\
             If the tag is missing, the manual path goes through the registry:\n\n\
             ```sh\ncellar tag --from sha256:abc123 --to rollback-pre-2026-09-08\nskiff deploy \
             --app forge --tag rollback-pre-2026-09-08\n```\n\nThe health gate holds for 30 s; \
             confirm Beacon is green before closing the window.",
            3_580,
        ),
        (
            "user",
            "Draft a note to the deploy channel about it.",
            3_400,
        ),
        (
            "assistant",
            "Drafted below. Nothing is sent from here — confirm it and Corvid opens with the body \
             prefilled.",
            3_380,
        ),
    ];
    for (role, content, age) in turns {
        state
            .store
            .add_message(&Message {
                id: new_id("m"),
                conversation_id: pinned.id.clone(),
                role: role.to_string(),
                content: content.to_string(),
                created_at: now - age,
            })
            .await
            .expect("in-memory seed never fails");
    }

    state
        .store
        .add_action(&ProposedAction {
            id: new_id("a"),
            conversation_id: pinned.id.clone(),
            kind: "mail".to_string(),
            title: "Rollback path for the Skiff deploy window".to_string(),
            body: "The rollback tag has to be minted before the window opens. If it is missing, \
                   retag the previous digest in Cellar and redeploy from the console."
                .to_string(),
            extra: "deploys@w33d.xyz".to_string(),
            deep_link: "https://mail.w33d.xyz/compose?to=deploys%40w33d.xyz".to_string(),
            status: "proposed".to_string(),
            created_at: now - 3_370,
        })
        .await
        .expect("in-memory seed never fails");

    state
        .store
        .add_message(&Message {
            id: new_id("m"),
            conversation_id: recent.id.clone(),
            role: "user".to_string(),
            content: "Who signs off the quarter close?".to_string(),
            created_at: now - 90_000,
        })
        .await
        .expect("in-memory seed never fails");
}
