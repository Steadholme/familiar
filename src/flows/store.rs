//! Storage: flows and runs.
//!
//! [`FlowStore`] is a small async trait with an in-memory and a PostgreSQL implementation, mirroring
//! the chat [`crate::store::Store`] seam (and named distinctly so the two never clash): handlers
//! depend only on the trait, so a FusionDB-backed store can drop in later. The PostgreSQL layer uses
//! ONLY portable standard SQL (TEXT/BIGINT, PRIMARY KEY/NOT NULL/DEFAULT, parameterized queries, a
//! plain index) and runtime queries (no compile-time macros), so the build needs NO database and the
//! same statements later run unchanged on FusionDB over pgwire. There is NO JSONB/array/SERIAL/
//! extension/vendor type anywhere.
//!
//! The trait is async: the axum handlers `.await` it directly on the serving runtime, and
//! `PgFlowStore` drives sqlx natively — there is NO `block_in_place` and NO sync-over-async bridge.

use std::sync::Mutex;

use async_trait::async_trait;
use thiserror::Error;

use crate::flows::model::{Flow, Run};
use crate::flows::{LIST_LIMIT, RUN_LIST_LIMIT};

/// Storage failure surfaced to the handler layer (mapped to a 500 `server_error`).
#[derive(Debug, Error)]
pub enum FlowStoreError {
    #[error("store error: {0}")]
    Backend(String),
}

/// Pluggable store for flows + runs.
#[async_trait]
pub trait FlowStore: Send + Sync {
    // --- flows ---------------------------------------------------------------
    /// Insert a new flow.
    async fn create_flow(&self, flow: &Flow) -> Result<(), FlowStoreError>;
    /// One flow by id.
    async fn get_flow(&self, id: &str) -> Result<Option<Flow>, FlowStoreError>;
    /// A user's flows, newest-first, capped at [`LIST_LIMIT`].
    async fn list_flows(&self, created_by: &str) -> Result<Vec<Flow>, FlowStoreError>;

    // --- runs ----------------------------------------------------------------
    /// Insert a run (typically `running`, before execution finishes).
    async fn create_run(&self, run: &Run) -> Result<(), FlowStoreError>;
    /// Mark a run finished: set status/output/transcript/finished_at by id.
    async fn finish_run(
        &self,
        id: &str,
        status: &str,
        output: &str,
        transcript: &str,
        finished_at: i64,
    ) -> Result<(), FlowStoreError>;
    /// One run by id.
    async fn get_run(&self, id: &str) -> Result<Option<Run>, FlowStoreError>;
    /// Recent runs across the flows owned by `created_by`, newest-first, capped at
    /// [`RUN_LIST_LIMIT`].
    async fn list_runs(&self, created_by: &str) -> Result<Vec<Run>, FlowStoreError>;
}

// --------------------------------------------------------------------------------------
// In-memory store (the default; keeps the whole service database-free for dev + tests).
// --------------------------------------------------------------------------------------

/// In-memory [`FlowStore`]. Each `Mutex<Vec<_>>` critical section is fully synchronous (no `.await`
/// held across the guard), so the std `Mutex` is correct here.
#[derive(Default)]
pub struct InMemoryFlowStore {
    flows: Mutex<Vec<Flow>>,
    runs: Mutex<Vec<Run>>,
}

impl InMemoryFlowStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// The set of flow ids owned by `created_by` (used to scope the run list).
    fn owned_flow_ids(&self, created_by: &str) -> Vec<String> {
        self.flows
            .lock()
            .expect("flows lock poisoned")
            .iter()
            .filter(|f| f.created_by == created_by)
            .map(|f| f.id.clone())
            .collect()
    }
}

#[async_trait]
impl FlowStore for InMemoryFlowStore {
    async fn create_flow(&self, flow: &Flow) -> Result<(), FlowStoreError> {
        self.flows
            .lock()
            .expect("flows lock poisoned")
            .push(flow.clone());
        Ok(())
    }

    async fn get_flow(&self, id: &str) -> Result<Option<Flow>, FlowStoreError> {
        Ok(self
            .flows
            .lock()
            .expect("flows lock poisoned")
            .iter()
            .find(|f| f.id == id)
            .cloned())
    }

    async fn list_flows(&self, created_by: &str) -> Result<Vec<Flow>, FlowStoreError> {
        let mut v: Vec<Flow> = self
            .flows
            .lock()
            .expect("flows lock poisoned")
            .iter()
            .filter(|f| f.created_by == created_by)
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        v.truncate(LIST_LIMIT);
        Ok(v)
    }

    async fn create_run(&self, run: &Run) -> Result<(), FlowStoreError> {
        self.runs
            .lock()
            .expect("runs lock poisoned")
            .push(run.clone());
        Ok(())
    }

    async fn finish_run(
        &self,
        id: &str,
        status: &str,
        output: &str,
        transcript: &str,
        finished_at: i64,
    ) -> Result<(), FlowStoreError> {
        let mut runs = self.runs.lock().expect("runs lock poisoned");
        if let Some(run) = runs.iter_mut().find(|r| r.id == id) {
            run.status = status.to_string();
            run.output = output.to_string();
            run.transcript = transcript.to_string();
            run.finished_at = finished_at;
        }
        Ok(())
    }

    async fn get_run(&self, id: &str) -> Result<Option<Run>, FlowStoreError> {
        Ok(self
            .runs
            .lock()
            .expect("runs lock poisoned")
            .iter()
            .find(|r| r.id == id)
            .cloned())
    }

    async fn list_runs(&self, created_by: &str) -> Result<Vec<Run>, FlowStoreError> {
        let owned = self.owned_flow_ids(created_by);
        let mut v: Vec<Run> = self
            .runs
            .lock()
            .expect("runs lock poisoned")
            .iter()
            .filter(|r| owned.iter().any(|id| id == &r.flow_id))
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        v.truncate(RUN_LIST_LIMIT);
        Ok(v)
    }
}

// --------------------------------------------------------------------------------------
// PostgreSQL-backed store (portable: standard SQL, runtime queries, no macros).
// --------------------------------------------------------------------------------------
//
// Selected at runtime by `FAMILIAR_STORE=postgres`. Each method drives sqlx natively and the
// handlers `.await` it on the serving runtime — NO `block_in_place`, NO sync-over-async. The DB
// enforces the PRIMARY KEY constraints, so no in-process serializer is needed.

use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::Row;

/// PostgreSQL-backed [`FlowStore`]. Holds just a `PgPool`.
pub struct PgFlowStore {
    pool: PgPool,
}

impl PgFlowStore {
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
            "CREATE TABLE IF NOT EXISTS flows (\
                 id TEXT PRIMARY KEY, \
                 name TEXT NOT NULL, \
                 description TEXT NOT NULL DEFAULT '', \
                 steps TEXT NOT NULL DEFAULT '', \
                 created_by TEXT NOT NULL DEFAULT '', \
                 created_at BIGINT\
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_flows_owner ON flows (created_by, created_at)")
            .execute(&self.pool)
            .await?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS runs (\
                 id TEXT PRIMARY KEY, \
                 flow_id TEXT NOT NULL, \
                 status TEXT NOT NULL DEFAULT 'running', \
                 input TEXT NOT NULL DEFAULT '', \
                 output TEXT NOT NULL DEFAULT '', \
                 transcript TEXT NOT NULL DEFAULT '', \
                 created_at BIGINT, \
                 finished_at BIGINT NOT NULL DEFAULT 0\
             )",
        )
        .execute(&self.pool)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS idx_runs_flow ON runs (flow_id, created_at)")
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    fn flow_from_row(row: &PgRow) -> Result<Flow, sqlx::Error> {
        Ok(Flow {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            description: row.try_get("description")?,
            steps: row.try_get("steps")?,
            created_by: row.try_get("created_by")?,
            created_at: row.try_get("created_at")?,
        })
    }

    fn run_from_row(row: &PgRow) -> Result<Run, sqlx::Error> {
        Ok(Run {
            id: row.try_get("id")?,
            flow_id: row.try_get("flow_id")?,
            status: row.try_get("status")?,
            input: row.try_get("input")?,
            output: row.try_get("output")?,
            transcript: row.try_get("transcript")?,
            created_at: row.try_get("created_at")?,
            finished_at: row.try_get("finished_at")?,
        })
    }
}

#[async_trait]
impl FlowStore for PgFlowStore {
    async fn create_flow(&self, flow: &Flow) -> Result<(), FlowStoreError> {
        sqlx::query(
            "INSERT INTO flows (id, name, description, steps, created_by, created_at) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&flow.id)
        .bind(&flow.name)
        .bind(&flow.description)
        .bind(&flow.steps)
        .bind(&flow.created_by)
        .bind(flow.created_at)
        .execute(&self.pool)
        .await
        .map_err(|e| FlowStoreError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn get_flow(&self, id: &str) -> Result<Option<Flow>, FlowStoreError> {
        let row = sqlx::query(
            "SELECT id, name, description, steps, created_by, created_at \
             FROM flows WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| FlowStoreError::Backend(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(
                Self::flow_from_row(&r).map_err(|e| FlowStoreError::Backend(e.to_string()))?,
            )),
            None => Ok(None),
        }
    }

    async fn list_flows(&self, created_by: &str) -> Result<Vec<Flow>, FlowStoreError> {
        let rows = sqlx::query(
            "SELECT id, name, description, steps, created_by, created_at \
             FROM flows WHERE created_by = $1 ORDER BY created_at DESC, id DESC LIMIT $2",
        )
        .bind(created_by)
        .bind(LIST_LIMIT as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| FlowStoreError::Backend(e.to_string()))?;
        rows.iter()
            .map(Self::flow_from_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| FlowStoreError::Backend(e.to_string()))
    }

    async fn create_run(&self, run: &Run) -> Result<(), FlowStoreError> {
        sqlx::query(
            "INSERT INTO runs \
                 (id, flow_id, status, input, output, transcript, created_at, finished_at) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) ON CONFLICT (id) DO NOTHING",
        )
        .bind(&run.id)
        .bind(&run.flow_id)
        .bind(&run.status)
        .bind(&run.input)
        .bind(&run.output)
        .bind(&run.transcript)
        .bind(run.created_at)
        .bind(run.finished_at)
        .execute(&self.pool)
        .await
        .map_err(|e| FlowStoreError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn finish_run(
        &self,
        id: &str,
        status: &str,
        output: &str,
        transcript: &str,
        finished_at: i64,
    ) -> Result<(), FlowStoreError> {
        sqlx::query(
            "UPDATE runs SET status = $1, output = $2, transcript = $3, finished_at = $4 \
             WHERE id = $5",
        )
        .bind(status)
        .bind(output)
        .bind(transcript)
        .bind(finished_at)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| FlowStoreError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn get_run(&self, id: &str) -> Result<Option<Run>, FlowStoreError> {
        let row = sqlx::query(
            "SELECT id, flow_id, status, input, output, transcript, created_at, finished_at \
             FROM runs WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| FlowStoreError::Backend(e.to_string()))?;
        match row {
            Some(r) => Ok(Some(
                Self::run_from_row(&r).map_err(|e| FlowStoreError::Backend(e.to_string()))?,
            )),
            None => Ok(None),
        }
    }

    async fn list_runs(&self, created_by: &str) -> Result<Vec<Run>, FlowStoreError> {
        let rows = sqlx::query(
            "SELECT r.id, r.flow_id, r.status, r.input, r.output, r.transcript, r.created_at, \
                    r.finished_at \
             FROM runs r JOIN flows f ON r.flow_id = f.id \
             WHERE f.created_by = $1 \
             ORDER BY r.created_at DESC, r.id DESC LIMIT $2",
        )
        .bind(created_by)
        .bind(RUN_LIST_LIMIT as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| FlowStoreError::Backend(e.to_string()))?;
        rows.iter()
            .map(Self::run_from_row)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| FlowStoreError::Backend(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(id: &str, owner: &str) -> Flow {
        Flow {
            id: id.to_string(),
            name: "demo".to_string(),
            description: String::new(),
            steps: "a: do {{input}}".to_string(),
            created_by: owner.to_string(),
            created_at: 1,
        }
    }

    fn run(id: &str, flow_id: &str) -> Run {
        Run {
            id: id.to_string(),
            flow_id: flow_id.to_string(),
            status: "running".to_string(),
            input: "in".to_string(),
            output: String::new(),
            transcript: String::new(),
            created_at: 1,
            finished_at: 0,
        }
    }

    #[tokio::test]
    async fn flows_scoped_to_owner() {
        let store = InMemoryFlowStore::new();
        store.create_flow(&flow("f1", "alice")).await.unwrap();
        store.create_flow(&flow("f2", "bob")).await.unwrap();
        let alice = store.list_flows("alice").await.unwrap();
        assert_eq!(alice.len(), 1);
        assert_eq!(alice[0].id, "f1");
        assert_eq!(
            store.get_flow("f2").await.unwrap().unwrap().created_by,
            "bob"
        );
    }

    #[tokio::test]
    async fn run_create_finish_and_scoped_list() {
        let store = InMemoryFlowStore::new();
        store.create_flow(&flow("f1", "alice")).await.unwrap();
        store.create_flow(&flow("f2", "bob")).await.unwrap();
        store.create_run(&run("r1", "f1")).await.unwrap();
        store.create_run(&run("r2", "f2")).await.unwrap();

        store
            .finish_run("r1", "done", "final", "[]", 99)
            .await
            .unwrap();
        let r1 = store.get_run("r1").await.unwrap().unwrap();
        assert_eq!(r1.status, "done");
        assert_eq!(r1.output, "final");
        assert_eq!(r1.finished_at, 99);

        // Alice only sees runs of her own flows.
        let alice_runs = store.list_runs("alice").await.unwrap();
        assert_eq!(alice_runs.len(), 1);
        assert_eq!(alice_runs[0].id, "r1");
    }
}
