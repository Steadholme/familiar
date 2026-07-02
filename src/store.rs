//! Conversation + message storage.
//!
//! `Store` is a small async trait with an in-memory and a PostgreSQL implementation, mirroring the
//! inkwell/relay seam: handlers depend only on the trait, so a FusionDB-backed store can drop in
//! later. The PostgreSQL layer uses ONLY portable standard SQL (TEXT/BIGINT, PK/NOT NULL/DEFAULT,
//! parameterized queries, CREATE INDEX) and runtime queries (no compile-time macros), so the build
//! needs NO database and the same statements later run unchanged on FusionDB over pgwire.
//!
//! The methods are `async`: the axum handlers `.await` them directly on the serving runtime, and
//! `PgStore` drives sqlx natively — there is NO `block_in_place` and NO sync-over-async bridge, so
//! a DB round-trip never blocks a worker thread.

use std::sync::Mutex;

use async_trait::async_trait;
use thiserror::Error;

use crate::config::{ACTION_LIST_LIMIT, CONV_LIST_LIMIT, MSG_LIST_LIMIT, PROMPT_LIST_LIMIT};

/// Action status constants (kept here so the handlers and store agree).
pub const ACTION_PROPOSED: &str = "proposed";
pub const ACTION_CONFIRMED: &str = "confirmed";
pub const ACTION_DISMISSED: &str = "dismissed";

/// A conversation (maps 1:1 to a `conversations` row).
#[derive(Clone, Debug)]
pub struct Conversation {
    pub id: String,
    pub user_sub: String,
    pub title: String,
    /// Pinned conversations float to the top of the sidebar (before the recency sort).
    pub pinned: bool,
    /// Optional per-conversation system prompt (persona) prepended to the Relay message array.
    /// Empty string = today's behavior (only the global persona is sent).
    pub system_prompt: String,
    /// Optional per-conversation reference block injected as a system message after persona.
    /// Empty string = today's behavior.
    pub knowledge: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A single message (maps 1:1 to a `messages` row). `role` is `user` | `assistant` | `system`.
#[derive(Clone, Debug)]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
}

/// A proposed action drafted by the assistant and awaiting the user's confirm/dismiss (maps 1:1 to
/// an `actions` row). It carries the drafted content plus the prefilled sibling deep link; Familiar
/// NEVER commits it — the user opens `deep_link` and commits in the real app through the gateway.
#[derive(Clone, Debug)]
pub struct ProposedAction {
    pub id: String,
    pub conversation_id: String,
    /// `blog` | `schedule` | `mail` (see [`crate::actions::ActionKind`]).
    pub kind: String,
    /// Blog title / event title / mail subject.
    pub title: String,
    /// Drafted body (markdown/text).
    pub body: String,
    /// Kind-specific extra: the schedule time phrase or the mail recipient (empty otherwise).
    pub extra: String,
    /// The prefilled sibling compose URL (the deep link).
    pub deep_link: String,
    /// `proposed` | `confirmed` | `dismissed`.
    pub status: String,
    pub created_at: i64,
}

/// A reusable prompt template owned by one SSO subject.
#[derive(Clone, Debug)]
pub struct PromptTemplate {
    pub id: String,
    pub owner_sub: String,
    pub title: String,
    pub body: String,
    pub created_at: i64,
}

/// A public read-only share token for one conversation.
#[derive(Clone, Debug)]
pub struct ConversationShare {
    pub token: String,
    pub conversation_id: String,
    pub created_at: i64,
    pub revoked: bool,
}

/// Storage failure surfaced to the handler layer.
#[derive(Debug, Error)]
pub enum StoreError {
    /// A row with this id already exists (server ids are collision-free, so this is a backend bug).
    #[error("id already exists: {0}")]
    Conflict(String),
    /// Backend I/O failure (mapped to a 500).
    #[error("store error: {0}")]
    Backend(String),
}

/// Pluggable conversation/message store.
#[async_trait]
pub trait Store: Send + Sync {
    /// A user's conversations, most-recently-updated first, capped at [`CONV_LIST_LIMIT`].
    async fn list_conversations(&self, user_sub: &str) -> Vec<Conversation>;
    /// One conversation by id (ownership is enforced in the handler).
    async fn get_conversation(&self, id: &str) -> Option<Conversation>;
    /// Insert a new conversation.
    async fn create_conversation(&self, conv: &Conversation) -> Result<(), StoreError>;
    /// Update a conversation's title + `updated_at` (called after each turn). Leaves `pinned` and
    /// `system_prompt` untouched.
    async fn update_conversation(
        &self,
        id: &str,
        title: &str,
        updated_at: i64,
    ) -> Result<(), StoreError>;
    /// Set a conversation's `pinned` flag (pinned conversations sort first in the sidebar).
    async fn set_conversation_pinned(&self, id: &str, pinned: bool) -> Result<(), StoreError>;
    /// Set a conversation's per-conversation system prompt (persona). Empty clears it back to the
    /// default (global-persona-only) behavior.
    async fn set_conversation_system_prompt(
        &self,
        id: &str,
        system_prompt: &str,
    ) -> Result<(), StoreError>;
    /// Set a conversation's lightweight reference text. Empty clears it back to no extra context.
    async fn set_conversation_knowledge(&self, id: &str, knowledge: &str)
        -> Result<(), StoreError>;
    /// Delete a conversation AND all of its messages (ownership is enforced in the handler).
    /// Idempotent: deleting an unknown id is a no-op success.
    async fn delete_conversation(&self, id: &str) -> Result<(), StoreError>;
    /// A conversation's messages, oldest-first, capped at [`MSG_LIST_LIMIT`].
    async fn list_messages(&self, conversation_id: &str) -> Vec<Message>;
    /// Append a message to a conversation.
    async fn add_message(&self, message: &Message) -> Result<(), StoreError>;
    /// Delete a single message by id (used to drop the trailing assistant turn before a regenerate).
    /// Idempotent: deleting an unknown id is a no-op success.
    async fn delete_message(&self, id: &str) -> Result<(), StoreError>;

    // --- proposed actions (confirm-before-commit) ----------------------------
    /// Persist a proposed action on a conversation.
    async fn add_action(&self, action: &ProposedAction) -> Result<(), StoreError>;
    /// A conversation's proposed actions, oldest-first, capped at [`ACTION_LIST_LIMIT`].
    async fn list_actions(&self, conversation_id: &str) -> Vec<ProposedAction>;
    /// One proposed action by id (ownership is enforced via its conversation in the handler).
    async fn get_action(&self, id: &str) -> Option<ProposedAction>;
    /// Set a proposed action's status (`confirmed` / `dismissed`).
    async fn set_action_status(&self, id: &str, status: &str) -> Result<(), StoreError>;

    // --- reusable prompt templates -------------------------------------------
    /// A user's saved prompt templates, newest-first, capped at [`PROMPT_LIST_LIMIT`].
    async fn list_prompts(&self, owner_sub: &str) -> Vec<PromptTemplate>;
    /// One prompt template by id (ownership is enforced in the handler).
    async fn get_prompt(&self, id: &str) -> Option<PromptTemplate>;
    /// Insert a new prompt template.
    async fn create_prompt(&self, prompt: &PromptTemplate) -> Result<(), StoreError>;
    /// Update a prompt template's title/body.
    async fn update_prompt(&self, id: &str, title: &str, body: &str) -> Result<(), StoreError>;
    /// Delete a prompt template.
    async fn delete_prompt(&self, id: &str) -> Result<(), StoreError>;

    // --- public conversation shares ------------------------------------------
    /// Persist a public share token for a conversation.
    async fn create_conversation_share(&self, share: &ConversationShare) -> Result<(), StoreError>;
    /// One share token by public token.
    async fn get_conversation_share(&self, token: &str) -> Option<ConversationShare>;
    /// A conversation's share tokens, newest-first.
    async fn list_conversation_shares(&self, conversation_id: &str) -> Vec<ConversationShare>;
    /// Mark a public share token revoked.
    async fn revoke_conversation_share(&self, token: &str) -> Result<(), StoreError>;
}

// --------------------------------------------------------------------------------------
// In-memory store (the default; keeps the whole service database-free for dev + tests).
// --------------------------------------------------------------------------------------

#[derive(Default)]
pub struct InMemoryStore {
    conversations: Mutex<Vec<Conversation>>,
    messages: Mutex<Vec<Message>>,
    actions: Mutex<Vec<ProposedAction>>,
    prompts: Mutex<Vec<PromptTemplate>>,
    shares: Mutex<Vec<ConversationShare>>,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl Store for InMemoryStore {
    // The std `Mutex` is fine throughout: each critical section is fully synchronous (no `.await`
    // inside), so a guard is never held across a yield point.
    async fn list_conversations(&self, user_sub: &str) -> Vec<Conversation> {
        let convs = self
            .conversations
            .lock()
            .expect("conversations lock poisoned");
        let mut v: Vec<Conversation> = convs
            .iter()
            .filter(|c| c.user_sub == user_sub)
            .cloned()
            .collect();
        // Pinned first, then most-recently-updated; ties broken by id so output is stable.
        v.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| b.id.cmp(&a.id))
        });
        v.truncate(CONV_LIST_LIMIT);
        v
    }

    async fn get_conversation(&self, id: &str) -> Option<Conversation> {
        self.conversations
            .lock()
            .expect("conversations lock poisoned")
            .iter()
            .find(|c| c.id == id)
            .cloned()
    }

    async fn create_conversation(&self, conv: &Conversation) -> Result<(), StoreError> {
        let mut convs = self
            .conversations
            .lock()
            .expect("conversations lock poisoned");
        if convs.iter().any(|c| c.id == conv.id) {
            return Err(StoreError::Conflict(conv.id.clone()));
        }
        convs.push(conv.clone());
        Ok(())
    }

    async fn update_conversation(
        &self,
        id: &str,
        title: &str,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        let mut convs = self
            .conversations
            .lock()
            .expect("conversations lock poisoned");
        match convs.iter_mut().find(|c| c.id == id) {
            Some(existing) => {
                existing.title = title.to_string();
                existing.updated_at = updated_at;
                Ok(())
            }
            None => Err(StoreError::Backend(format!("no conversation with id {id}"))),
        }
    }

    async fn set_conversation_pinned(&self, id: &str, pinned: bool) -> Result<(), StoreError> {
        let mut convs = self
            .conversations
            .lock()
            .expect("conversations lock poisoned");
        match convs.iter_mut().find(|c| c.id == id) {
            Some(existing) => {
                existing.pinned = pinned;
                Ok(())
            }
            None => Err(StoreError::Backend(format!("no conversation with id {id}"))),
        }
    }

    async fn set_conversation_system_prompt(
        &self,
        id: &str,
        system_prompt: &str,
    ) -> Result<(), StoreError> {
        let mut convs = self
            .conversations
            .lock()
            .expect("conversations lock poisoned");
        match convs.iter_mut().find(|c| c.id == id) {
            Some(existing) => {
                existing.system_prompt = system_prompt.to_string();
                Ok(())
            }
            None => Err(StoreError::Backend(format!("no conversation with id {id}"))),
        }
    }

    async fn set_conversation_knowledge(
        &self,
        id: &str,
        knowledge: &str,
    ) -> Result<(), StoreError> {
        let mut convs = self
            .conversations
            .lock()
            .expect("conversations lock poisoned");
        match convs.iter_mut().find(|c| c.id == id) {
            Some(existing) => {
                existing.knowledge = knowledge.to_string();
                Ok(())
            }
            None => Err(StoreError::Backend(format!("no conversation with id {id}"))),
        }
    }

    async fn delete_conversation(&self, id: &str) -> Result<(), StoreError> {
        self.conversations
            .lock()
            .expect("conversations lock poisoned")
            .retain(|c| c.id != id);
        self.messages
            .lock()
            .expect("messages lock poisoned")
            .retain(|m| m.conversation_id != id);
        self.actions
            .lock()
            .expect("actions lock poisoned")
            .retain(|a| a.conversation_id != id);
        self.shares
            .lock()
            .expect("shares lock poisoned")
            .retain(|s| s.conversation_id != id);
        Ok(())
    }

    async fn list_messages(&self, conversation_id: &str) -> Vec<Message> {
        let msgs = self.messages.lock().expect("messages lock poisoned");
        let mut v: Vec<Message> = msgs
            .iter()
            .filter(|m| m.conversation_id == conversation_id)
            .cloned()
            .collect();
        // Oldest-first; ties broken by id so output is stable.
        v.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        v.truncate(MSG_LIST_LIMIT);
        v
    }

    async fn add_message(&self, message: &Message) -> Result<(), StoreError> {
        let mut msgs = self.messages.lock().expect("messages lock poisoned");
        if msgs.iter().any(|m| m.id == message.id) {
            return Err(StoreError::Conflict(message.id.clone()));
        }
        msgs.push(message.clone());
        Ok(())
    }

    async fn delete_message(&self, id: &str) -> Result<(), StoreError> {
        self.messages
            .lock()
            .expect("messages lock poisoned")
            .retain(|m| m.id != id);
        Ok(())
    }

    async fn add_action(&self, action: &ProposedAction) -> Result<(), StoreError> {
        let mut actions = self.actions.lock().expect("actions lock poisoned");
        if actions.iter().any(|a| a.id == action.id) {
            return Err(StoreError::Conflict(action.id.clone()));
        }
        actions.push(action.clone());
        Ok(())
    }

    async fn list_actions(&self, conversation_id: &str) -> Vec<ProposedAction> {
        let actions = self.actions.lock().expect("actions lock poisoned");
        let mut v: Vec<ProposedAction> = actions
            .iter()
            .filter(|a| a.conversation_id == conversation_id)
            .cloned()
            .collect();
        // Oldest-first; ties broken by id so output is stable.
        v.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        v.truncate(ACTION_LIST_LIMIT);
        v
    }

    async fn get_action(&self, id: &str) -> Option<ProposedAction> {
        self.actions
            .lock()
            .expect("actions lock poisoned")
            .iter()
            .find(|a| a.id == id)
            .cloned()
    }

    async fn set_action_status(&self, id: &str, status: &str) -> Result<(), StoreError> {
        let mut actions = self.actions.lock().expect("actions lock poisoned");
        match actions.iter_mut().find(|a| a.id == id) {
            Some(a) => {
                a.status = status.to_string();
                Ok(())
            }
            None => Err(StoreError::Backend(format!("no action with id {id}"))),
        }
    }

    async fn list_prompts(&self, owner_sub: &str) -> Vec<PromptTemplate> {
        let prompts = self.prompts.lock().expect("prompts lock poisoned");
        let mut v: Vec<PromptTemplate> = prompts
            .iter()
            .filter(|p| p.owner_sub == owner_sub)
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        v.truncate(PROMPT_LIST_LIMIT);
        v
    }

    async fn get_prompt(&self, id: &str) -> Option<PromptTemplate> {
        self.prompts
            .lock()
            .expect("prompts lock poisoned")
            .iter()
            .find(|p| p.id == id)
            .cloned()
    }

    async fn create_prompt(&self, prompt: &PromptTemplate) -> Result<(), StoreError> {
        let mut prompts = self.prompts.lock().expect("prompts lock poisoned");
        if prompts.iter().any(|p| p.id == prompt.id) {
            return Err(StoreError::Conflict(prompt.id.clone()));
        }
        prompts.push(prompt.clone());
        Ok(())
    }

    async fn update_prompt(&self, id: &str, title: &str, body: &str) -> Result<(), StoreError> {
        let mut prompts = self.prompts.lock().expect("prompts lock poisoned");
        match prompts.iter_mut().find(|p| p.id == id) {
            Some(existing) => {
                existing.title = title.to_string();
                existing.body = body.to_string();
                Ok(())
            }
            None => Err(StoreError::Backend(format!("no prompt with id {id}"))),
        }
    }

    async fn delete_prompt(&self, id: &str) -> Result<(), StoreError> {
        self.prompts
            .lock()
            .expect("prompts lock poisoned")
            .retain(|p| p.id != id);
        Ok(())
    }

    async fn create_conversation_share(&self, share: &ConversationShare) -> Result<(), StoreError> {
        let mut shares = self.shares.lock().expect("shares lock poisoned");
        if shares.iter().any(|s| s.token == share.token) {
            return Err(StoreError::Conflict(share.token.clone()));
        }
        shares.push(share.clone());
        Ok(())
    }

    async fn get_conversation_share(&self, token: &str) -> Option<ConversationShare> {
        self.shares
            .lock()
            .expect("shares lock poisoned")
            .iter()
            .find(|s| s.token == token)
            .cloned()
    }

    async fn list_conversation_shares(&self, conversation_id: &str) -> Vec<ConversationShare> {
        let shares = self.shares.lock().expect("shares lock poisoned");
        let mut v: Vec<ConversationShare> = shares
            .iter()
            .filter(|s| s.conversation_id == conversation_id)
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.token.cmp(&a.token))
        });
        v
    }

    async fn revoke_conversation_share(&self, token: &str) -> Result<(), StoreError> {
        let mut shares = self.shares.lock().expect("shares lock poisoned");
        match shares.iter_mut().find(|s| s.token == token) {
            Some(existing) => {
                existing.revoked = true;
                Ok(())
            }
            None => Err(StoreError::Backend(format!("no share with token {token}"))),
        }
    }
}

// --------------------------------------------------------------------------------------
// PostgreSQL-backed store (portable: standard SQL, runtime queries, no macros).
// --------------------------------------------------------------------------------------
//
// Selected at runtime by `FAMILIAR_STORE=postgres`. Each method drives sqlx natively and the
// handlers `.await` it on the serving runtime — NO `block_in_place`, NO sync-over-async.

use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;

/// PostgreSQL-backed [`Store`]. Holds just a `PgPool`.
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    /// Open a pooled connection. Async; call from within a Tokio runtime.
    pub async fn connect(database_url: &str) -> Result<Self, sqlx::Error> {
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .connect(database_url)
            .await?;
        Ok(Self::from_pool(pool))
    }

    /// Construct from an existing pool (used by tests that share a pool).
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Idempotent, portable migration. Standard SQL only — safe to run on every startup.
    pub async fn migrate(&self) -> Result<(), sqlx::Error> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS conversations (\
                 id TEXT PRIMARY KEY, \
                 user_sub TEXT NOT NULL, \
                 title TEXT NOT NULL DEFAULT 'New chat', \
                 created_at BIGINT NOT NULL, \
                 updated_at BIGINT NOT NULL\
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_conversations_user_updated \
             ON conversations (user_sub, updated_at)",
        )
        .execute(&self.pool)
        .await?;
        // Additive, idempotent columns (safe to re-run on every boot, no data migration): pinned
        // conversations sort first; system_prompt carries an optional per-conversation persona, and
        // knowledge carries lightweight per-thread reference text.
        // Portable BOOLEAN/TEXT only, defaulting so pre-existing rows keep today's behavior.
        sqlx::query(
            "ALTER TABLE conversations ADD COLUMN IF NOT EXISTS pinned BOOLEAN NOT NULL DEFAULT FALSE",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "ALTER TABLE conversations ADD COLUMN IF NOT EXISTS system_prompt TEXT NOT NULL DEFAULT ''",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "ALTER TABLE conversations ADD COLUMN IF NOT EXISTS knowledge TEXT NOT NULL DEFAULT ''",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS messages (\
                 id TEXT PRIMARY KEY, \
                 conversation_id TEXT NOT NULL, \
                 role TEXT NOT NULL, \
                 content TEXT NOT NULL, \
                 created_at BIGINT NOT NULL\
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_messages_conv_created \
             ON messages (conversation_id, created_at)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS actions (\
                 id TEXT PRIMARY KEY, \
                 conversation_id TEXT NOT NULL, \
                 kind TEXT NOT NULL, \
                 title TEXT NOT NULL DEFAULT '', \
                 body TEXT NOT NULL DEFAULT '', \
                 extra TEXT NOT NULL DEFAULT '', \
                 deep_link TEXT NOT NULL DEFAULT '', \
                 status TEXT NOT NULL DEFAULT 'proposed', \
                 created_at BIGINT NOT NULL\
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_actions_conv_created \
             ON actions (conversation_id, created_at)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS prompts (\
                 id TEXT PRIMARY KEY, \
                 owner_sub TEXT NOT NULL, \
                 title TEXT NOT NULL, \
                 body TEXT NOT NULL, \
                 created_at BIGINT NOT NULL\
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_prompts_owner_created \
             ON prompts (owner_sub, created_at)",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS conversation_shares (\
                 token TEXT PRIMARY KEY, \
                 conversation_id TEXT NOT NULL, \
                 created_at BIGINT NOT NULL, \
                 revoked BOOLEAN NOT NULL DEFAULT FALSE\
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_conversation_shares_conv_created \
             ON conversation_shares (conversation_id, created_at)",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    fn conv_from_row(row: &sqlx::postgres::PgRow) -> Result<Conversation, sqlx::Error> {
        Ok(Conversation {
            id: row.try_get("id")?,
            user_sub: row.try_get("user_sub")?,
            title: row.try_get("title")?,
            pinned: row.try_get("pinned")?,
            system_prompt: row.try_get("system_prompt")?,
            knowledge: row.try_get("knowledge")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }

    fn msg_from_row(row: &sqlx::postgres::PgRow) -> Result<Message, sqlx::Error> {
        Ok(Message {
            id: row.try_get("id")?,
            conversation_id: row.try_get("conversation_id")?,
            role: row.try_get("role")?,
            content: row.try_get("content")?,
            created_at: row.try_get("created_at")?,
        })
    }

    fn action_from_row(row: &sqlx::postgres::PgRow) -> Result<ProposedAction, sqlx::Error> {
        Ok(ProposedAction {
            id: row.try_get("id")?,
            conversation_id: row.try_get("conversation_id")?,
            kind: row.try_get("kind")?,
            title: row.try_get("title")?,
            body: row.try_get("body")?,
            extra: row.try_get("extra")?,
            deep_link: row.try_get("deep_link")?,
            status: row.try_get("status")?,
            created_at: row.try_get("created_at")?,
        })
    }

    fn prompt_from_row(row: &sqlx::postgres::PgRow) -> Result<PromptTemplate, sqlx::Error> {
        Ok(PromptTemplate {
            id: row.try_get("id")?,
            owner_sub: row.try_get("owner_sub")?,
            title: row.try_get("title")?,
            body: row.try_get("body")?,
            created_at: row.try_get("created_at")?,
        })
    }

    fn share_from_row(row: &sqlx::postgres::PgRow) -> Result<ConversationShare, sqlx::Error> {
        Ok(ConversationShare {
            token: row.try_get("token")?,
            conversation_id: row.try_get("conversation_id")?,
            created_at: row.try_get("created_at")?,
            revoked: row.try_get("revoked")?,
        })
    }

    async fn list_conversations_async(
        &self,
        user_sub: &str,
    ) -> Result<Vec<Conversation>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, user_sub, title, pinned, system_prompt, knowledge, created_at, updated_at \
             FROM conversations \
             WHERE user_sub = $1 ORDER BY pinned DESC, updated_at DESC, id DESC LIMIT $2",
        )
        .bind(user_sub)
        .bind(CONV_LIST_LIMIT as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::conv_from_row).collect()
    }

    async fn get_conversation_async(&self, id: &str) -> Result<Option<Conversation>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, user_sub, title, pinned, system_prompt, knowledge, created_at, updated_at \
             FROM conversations WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(r) => Ok(Some(Self::conv_from_row(&r)?)),
            None => Ok(None),
        }
    }

    async fn create_conversation_async(&self, c: &Conversation) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO conversations \
                 (id, user_sub, title, pinned, system_prompt, knowledge, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
        )
        .bind(&c.id)
        .bind(&c.user_sub)
        .bind(&c.title)
        .bind(c.pinned)
        .bind(&c.system_prompt)
        .bind(&c.knowledge)
        .bind(c.created_at)
        .bind(c.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn update_conversation_async(
        &self,
        id: &str,
        title: &str,
        updated_at: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE conversations SET title = $1, updated_at = $2 WHERE id = $3")
            .bind(title)
            .bind(updated_at)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn set_conversation_pinned_async(
        &self,
        id: &str,
        pinned: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE conversations SET pinned = $1 WHERE id = $2")
            .bind(pinned)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn set_conversation_system_prompt_async(
        &self,
        id: &str,
        system_prompt: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE conversations SET system_prompt = $1 WHERE id = $2")
            .bind(system_prompt)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn set_conversation_knowledge_async(
        &self,
        id: &str,
        knowledge: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE conversations SET knowledge = $1 WHERE id = $2")
            .bind(knowledge)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn list_messages_async(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<Message>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, conversation_id, role, content, created_at FROM messages \
             WHERE conversation_id = $1 ORDER BY created_at ASC, id ASC LIMIT $2",
        )
        .bind(conversation_id)
        .bind(MSG_LIST_LIMIT as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::msg_from_row).collect()
    }

    async fn add_message_async(&self, m: &Message) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO messages (id, conversation_id, role, content, created_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&m.id)
        .bind(&m.conversation_id)
        .bind(&m.role)
        .bind(&m.content)
        .bind(m.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn delete_conversation_async(&self, id: &str) -> Result<(), sqlx::Error> {
        // Child rows first (no FK cascade is declared — the schema stays portable), then the row.
        sqlx::query("DELETE FROM messages WHERE conversation_id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM actions WHERE conversation_id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM conversation_shares WHERE conversation_id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        sqlx::query("DELETE FROM conversations WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn delete_message_async(&self, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM messages WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn add_action_async(&self, a: &ProposedAction) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO actions \
                 (id, conversation_id, kind, title, body, extra, deep_link, status, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(&a.id)
        .bind(&a.conversation_id)
        .bind(&a.kind)
        .bind(&a.title)
        .bind(&a.body)
        .bind(&a.extra)
        .bind(&a.deep_link)
        .bind(&a.status)
        .bind(a.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_actions_async(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ProposedAction>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, conversation_id, kind, title, body, extra, deep_link, status, created_at \
             FROM actions WHERE conversation_id = $1 ORDER BY created_at ASC, id ASC LIMIT $2",
        )
        .bind(conversation_id)
        .bind(ACTION_LIST_LIMIT as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::action_from_row).collect()
    }

    async fn get_action_async(&self, id: &str) -> Result<Option<ProposedAction>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, conversation_id, kind, title, body, extra, deep_link, status, created_at \
             FROM actions WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(r) => Ok(Some(Self::action_from_row(&r)?)),
            None => Ok(None),
        }
    }

    async fn set_action_status_async(&self, id: &str, status: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE actions SET status = $1 WHERE id = $2")
            .bind(status)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn list_prompts_async(
        &self,
        owner_sub: &str,
    ) -> Result<Vec<PromptTemplate>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, owner_sub, title, body, created_at \
             FROM prompts WHERE owner_sub = $1 ORDER BY created_at DESC, id DESC LIMIT $2",
        )
        .bind(owner_sub)
        .bind(PROMPT_LIST_LIMIT as i64)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::prompt_from_row).collect()
    }

    async fn get_prompt_async(&self, id: &str) -> Result<Option<PromptTemplate>, sqlx::Error> {
        let row =
            sqlx::query("SELECT id, owner_sub, title, body, created_at FROM prompts WHERE id = $1")
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
        match row {
            Some(r) => Ok(Some(Self::prompt_from_row(&r)?)),
            None => Ok(None),
        }
    }

    async fn create_prompt_async(&self, p: &PromptTemplate) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO prompts (id, owner_sub, title, body, created_at) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(&p.id)
        .bind(&p.owner_sub)
        .bind(&p.title)
        .bind(&p.body)
        .bind(p.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn update_prompt_async(
        &self,
        id: &str,
        title: &str,
        body: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE prompts SET title = $1, body = $2 WHERE id = $3")
            .bind(title)
            .bind(body)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn delete_prompt_async(&self, id: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM prompts WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn create_conversation_share_async(
        &self,
        share: &ConversationShare,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO conversation_shares (token, conversation_id, created_at, revoked) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(&share.token)
        .bind(&share.conversation_id)
        .bind(share.created_at)
        .bind(share.revoked)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_conversation_share_async(
        &self,
        token: &str,
    ) -> Result<Option<ConversationShare>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT token, conversation_id, created_at, revoked \
             FROM conversation_shares WHERE token = $1",
        )
        .bind(token)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(r) => Ok(Some(Self::share_from_row(&r)?)),
            None => Ok(None),
        }
    }

    async fn list_conversation_shares_async(
        &self,
        conversation_id: &str,
    ) -> Result<Vec<ConversationShare>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT token, conversation_id, created_at, revoked \
             FROM conversation_shares \
             WHERE conversation_id = $1 ORDER BY created_at DESC, token DESC",
        )
        .bind(conversation_id)
        .fetch_all(&self.pool)
        .await?;
        rows.iter().map(Self::share_from_row).collect()
    }

    async fn revoke_conversation_share_async(&self, token: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE conversation_shares SET revoked = TRUE WHERE token = $1")
            .bind(token)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

/// True when a sqlx error is a UNIQUE/PK violation (Postgres SQLSTATE 23505).
fn is_unique_violation(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

#[async_trait]
impl Store for PgStore {
    async fn list_conversations(&self, user_sub: &str) -> Vec<Conversation> {
        self.list_conversations_async(user_sub)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "pg list_conversations failed");
                Vec::new()
            })
    }

    async fn get_conversation(&self, id: &str) -> Option<Conversation> {
        self.get_conversation_async(id).await.unwrap_or_else(|e| {
            tracing::error!(error = %e, "pg get_conversation failed");
            None
        })
    }

    async fn create_conversation(&self, conv: &Conversation) -> Result<(), StoreError> {
        self.create_conversation_async(conv).await.map_err(|e| {
            if is_unique_violation(&e) {
                StoreError::Conflict(conv.id.clone())
            } else {
                StoreError::Backend(e.to_string())
            }
        })
    }

    async fn update_conversation(
        &self,
        id: &str,
        title: &str,
        updated_at: i64,
    ) -> Result<(), StoreError> {
        self.update_conversation_async(id, title, updated_at)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn set_conversation_pinned(&self, id: &str, pinned: bool) -> Result<(), StoreError> {
        self.set_conversation_pinned_async(id, pinned)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn set_conversation_system_prompt(
        &self,
        id: &str,
        system_prompt: &str,
    ) -> Result<(), StoreError> {
        self.set_conversation_system_prompt_async(id, system_prompt)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn set_conversation_knowledge(
        &self,
        id: &str,
        knowledge: &str,
    ) -> Result<(), StoreError> {
        self.set_conversation_knowledge_async(id, knowledge)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn list_messages(&self, conversation_id: &str) -> Vec<Message> {
        self.list_messages_async(conversation_id)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "pg list_messages failed");
                Vec::new()
            })
    }

    async fn delete_conversation(&self, id: &str) -> Result<(), StoreError> {
        self.delete_conversation_async(id)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn add_message(&self, message: &Message) -> Result<(), StoreError> {
        self.add_message_async(message).await.map_err(|e| {
            if is_unique_violation(&e) {
                StoreError::Conflict(message.id.clone())
            } else {
                StoreError::Backend(e.to_string())
            }
        })
    }

    async fn delete_message(&self, id: &str) -> Result<(), StoreError> {
        self.delete_message_async(id)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn add_action(&self, action: &ProposedAction) -> Result<(), StoreError> {
        self.add_action_async(action).await.map_err(|e| {
            if is_unique_violation(&e) {
                StoreError::Conflict(action.id.clone())
            } else {
                StoreError::Backend(e.to_string())
            }
        })
    }

    async fn list_actions(&self, conversation_id: &str) -> Vec<ProposedAction> {
        self.list_actions_async(conversation_id)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "pg list_actions failed");
                Vec::new()
            })
    }

    async fn get_action(&self, id: &str) -> Option<ProposedAction> {
        self.get_action_async(id).await.unwrap_or_else(|e| {
            tracing::error!(error = %e, "pg get_action failed");
            None
        })
    }

    async fn set_action_status(&self, id: &str, status: &str) -> Result<(), StoreError> {
        self.set_action_status_async(id, status)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn list_prompts(&self, owner_sub: &str) -> Vec<PromptTemplate> {
        self.list_prompts_async(owner_sub)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "pg list_prompts failed");
                Vec::new()
            })
    }

    async fn get_prompt(&self, id: &str) -> Option<PromptTemplate> {
        self.get_prompt_async(id).await.unwrap_or_else(|e| {
            tracing::error!(error = %e, "pg get_prompt failed");
            None
        })
    }

    async fn create_prompt(&self, prompt: &PromptTemplate) -> Result<(), StoreError> {
        self.create_prompt_async(prompt).await.map_err(|e| {
            if is_unique_violation(&e) {
                StoreError::Conflict(prompt.id.clone())
            } else {
                StoreError::Backend(e.to_string())
            }
        })
    }

    async fn update_prompt(&self, id: &str, title: &str, body: &str) -> Result<(), StoreError> {
        self.update_prompt_async(id, title, body)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn delete_prompt(&self, id: &str) -> Result<(), StoreError> {
        self.delete_prompt_async(id)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }

    async fn create_conversation_share(&self, share: &ConversationShare) -> Result<(), StoreError> {
        self.create_conversation_share_async(share)
            .await
            .map_err(|e| {
                if is_unique_violation(&e) {
                    StoreError::Conflict(share.token.clone())
                } else {
                    StoreError::Backend(e.to_string())
                }
            })
    }

    async fn get_conversation_share(&self, token: &str) -> Option<ConversationShare> {
        self.get_conversation_share_async(token)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "pg get_conversation_share failed");
                None
            })
    }

    async fn list_conversation_shares(&self, conversation_id: &str) -> Vec<ConversationShare> {
        self.list_conversation_shares_async(conversation_id)
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "pg list_conversation_shares failed");
                Vec::new()
            })
    }

    async fn revoke_conversation_share(&self, token: &str) -> Result<(), StoreError> {
        self.revoke_conversation_share_async(token)
            .await
            .map_err(|e| StoreError::Backend(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conv(id: &str, user: &str, updated: i64) -> Conversation {
        Conversation {
            id: id.to_string(),
            user_sub: user.to_string(),
            title: "New chat".to_string(),
            pinned: false,
            system_prompt: String::new(),
            knowledge: String::new(),
            created_at: updated,
            updated_at: updated,
        }
    }

    /// A pinned conversation floats to the top of the list even when it is older than the rest.
    #[tokio::test]
    async fn pinned_conversations_sort_first() {
        let store = InMemoryStore::new();
        store
            .create_conversation(&conv("conv_a", "u1", 100))
            .await
            .unwrap();
        store
            .create_conversation(&conv("conv_b", "u1", 200))
            .await
            .unwrap();
        store
            .create_conversation(&conv("conv_c", "u1", 300))
            .await
            .unwrap();

        // Without a pin: pure recency (newest first).
        let ids: Vec<String> = store
            .list_conversations("u1")
            .await
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, vec!["conv_c", "conv_b", "conv_a"]);

        // Pin the OLDEST — it must now lead, the rest keeping their recency order.
        store.set_conversation_pinned("conv_a", true).await.unwrap();
        let ids: Vec<String> = store
            .list_conversations("u1")
            .await
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, vec!["conv_a", "conv_c", "conv_b"]);

        // Unpin restores pure recency.
        store
            .set_conversation_pinned("conv_a", false)
            .await
            .unwrap();
        let first = store.list_conversations("u1").await[0].id.clone();
        assert_eq!(first, "conv_c");
    }

    /// The per-conversation persona round-trips through the store; other conversations are untouched.
    #[tokio::test]
    async fn system_prompt_is_stored_per_conversation() {
        let store = InMemoryStore::new();
        store
            .create_conversation(&conv("conv_a", "u1", 100))
            .await
            .unwrap();
        store
            .create_conversation(&conv("conv_b", "u1", 100))
            .await
            .unwrap();

        store
            .set_conversation_system_prompt("conv_a", "Answer as a pirate.")
            .await
            .unwrap();

        let a = store.get_conversation("conv_a").await.unwrap();
        let b = store.get_conversation("conv_b").await.unwrap();
        assert_eq!(a.system_prompt, "Answer as a pirate.");
        assert!(b.system_prompt.is_empty(), "sibling conversation untouched");

        // A title update must NOT clobber the persona (or the pin).
        store.set_conversation_pinned("conv_a", true).await.unwrap();
        store
            .update_conversation("conv_a", "Renamed", 999)
            .await
            .unwrap();
        let a = store.get_conversation("conv_a").await.unwrap();
        assert_eq!(a.title, "Renamed");
        assert_eq!(
            a.system_prompt, "Answer as a pirate.",
            "persona preserved across rename"
        );
        assert!(a.pinned, "pin preserved across rename");
    }

    /// Knowledge is conversation-local and survives title updates like the persona field.
    #[tokio::test]
    async fn knowledge_is_stored_per_conversation() {
        let store = InMemoryStore::new();
        store
            .create_conversation(&conv("conv_a", "u1", 100))
            .await
            .unwrap();
        store
            .create_conversation(&conv("conv_b", "u1", 100))
            .await
            .unwrap();

        store
            .set_conversation_knowledge("conv_a", "Cluster: holdfast-prod")
            .await
            .unwrap();

        let a = store.get_conversation("conv_a").await.unwrap();
        let b = store.get_conversation("conv_b").await.unwrap();
        assert_eq!(a.knowledge, "Cluster: holdfast-prod");
        assert!(b.knowledge.is_empty(), "sibling conversation untouched");

        store
            .update_conversation("conv_a", "Renamed", 999)
            .await
            .unwrap();
        let a = store.get_conversation("conv_a").await.unwrap();
        assert_eq!(a.knowledge, "Cluster: holdfast-prod");
    }

    /// Prompt templates are owner-scoped in list views and editable by id.
    #[tokio::test]
    async fn prompts_round_trip_by_owner() {
        let store = InMemoryStore::new();
        store
            .create_prompt(&PromptTemplate {
                id: "prompt_a".to_string(),
                owner_sub: "u1".to_string(),
                title: "Incident".to_string(),
                body: "Summarize the incident.".to_string(),
                created_at: 100,
            })
            .await
            .unwrap();
        store
            .create_prompt(&PromptTemplate {
                id: "prompt_b".to_string(),
                owner_sub: "u2".to_string(),
                title: "Private".to_string(),
                body: "Do not show to u1.".to_string(),
                created_at: 200,
            })
            .await
            .unwrap();

        let prompts = store.list_prompts("u1").await;
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].id, "prompt_a");

        store
            .update_prompt("prompt_a", "Updated", "Updated body")
            .await
            .unwrap();
        let p = store.get_prompt("prompt_a").await.unwrap();
        assert_eq!(p.title, "Updated");
        assert_eq!(p.body, "Updated body");

        store.delete_prompt("prompt_a").await.unwrap();
        assert!(store.get_prompt("prompt_a").await.is_none());
    }

    /// Share tokens can be revoked and are removed with their conversation.
    #[tokio::test]
    async fn conversation_shares_revoke_and_delete_with_conversation() {
        let store = InMemoryStore::new();
        store
            .create_conversation(&conv("conv_a", "u1", 100))
            .await
            .unwrap();
        store
            .create_conversation_share(&ConversationShare {
                token: "share_a".to_string(),
                conversation_id: "conv_a".to_string(),
                created_at: 101,
                revoked: false,
            })
            .await
            .unwrap();

        let shares = store.list_conversation_shares("conv_a").await;
        assert_eq!(shares.len(), 1);
        assert!(!shares[0].revoked);

        store.revoke_conversation_share("share_a").await.unwrap();
        assert!(
            store
                .get_conversation_share("share_a")
                .await
                .unwrap()
                .revoked
        );

        store.delete_conversation("conv_a").await.unwrap();
        assert!(store.get_conversation_share("share_a").await.is_none());
    }
}
