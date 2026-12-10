//! Where `noetl serve` keeps agent tasks.
//!
//! - [`TaskStore::Memory`] (the default) is the original store: a bounded map,
//!   lost on restart.
//! - [`TaskStore::Sqlite`] (`--task-db FILE`) persists every task, including
//!   its input, to a SQLite file. That is what lets a restart recover:
//!   - a task finished before the restart still answers `GET /api/agents/tasks/{id}`;
//!   - a task that was **working** when the process stopped is run again
//!     (at-least-once, up to [`MAX_ATTEMPTS`] starts, then failed by name);
//!   - a callback that was not yet delivered is delivered.
//!
//! The file is created `0600` on Unix: rows hold task inputs and callback
//! tokens.
//!
//! Webhook tasks (`mode: async`, or a sync route with `persist:` other than
//! `none`) share the table, marked `kind = 'hook'`. What a hook row keeps
//! follows the route's [`Persist`] policy: with `none` (the default) the
//! request body never reaches the file (`args` is `{}`), nor the result, nor
//! the error text; `result` adds the scrubbed result; only
//! `input_and_result` keeps the (defanged, validated) body, and is the only
//! hook task a restart reruns. A finished hook row expires `retention_secs`
//! after it finished and is deleted by [`TaskStore::sweep`].
//!
//! Schema versions (`PRAGMA user_version`): 0/1 is the 9.x file (agent tasks
//! only); 2 adds `kind`, `persist`, `expires_at` and
//! `timed_out`; [`SCHEMA_VERSION`] 3 adds the `webhook_delivery` table
//! (idempotency keys, see [`Claim`]). An older file is migrated in place
//! when opened; a newer one
//! is refused. A 9.x binary does not check the version: do not point one at
//! a migrated file (it would treat webhook rows as agent tasks).
//! `secure_delete` is on, so expired rows are overwritten in the file (the
//! WAL keeps recent pages until its next checkpoint).

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{Map, Value};

use super::{Task, TaskState, Tasks};

/// Starts of one task before a restart gives up on it.
pub const MAX_ATTEMPTS: i64 = 3;
/// Finished rows kept in the file; the oldest finished ones are deleted first.
pub const MAX_DURABLE_TASKS: i64 = 10_000;
/// The task db schema this build writes (`PRAGMA user_version`).
pub const SCHEMA_VERSION: i64 = 3;
/// Idempotency keys remembered without `--task-db` (oldest dropped first).
pub const MAX_MEMORY_DELIVERIES: usize = 10_000;

/// A webhook delivery remembered under its idempotency key. Of the key
/// and the raw body only digests are kept; `outcome` is the HTTP status and,
/// when the route's `persist` allows it, the response body.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
    pub body_sha256: String,
    pub task_id: String,
    /// `None` while the first delivery is still running.
    pub outcome: Option<(u16, Option<Value>)>,
    pub expires_at: i64,
}

/// The result of claiming an idempotency key.
#[derive(Debug, Clone, PartialEq)]
pub enum Claim {
    /// First delivery (or the previous claim expired or was released): run it.
    New,
    /// Seen before and not expired.
    Existing(Delivery),
}

/// The memory store's idempotency keys: a bounded map, oldest first out.
#[derive(Default)]
pub(crate) struct Deliveries {
    by_key: std::collections::HashMap<(String, String), Delivery>,
    order: std::collections::VecDeque<(String, String)>,
}

impl Deliveries {
    fn claim(&mut self, key: (String, String), d: Delivery, now_ms: i64) -> Claim {
        if let Some(e) = self.by_key.get(&key) {
            if e.expires_at > now_ms {
                return Claim::Existing(e.clone());
            }
            // Claimed again after it expired: it is the newest key now.
            self.order.retain(|k| k != &key);
            self.order.push_back(key.clone());
        } else {
            while self.by_key.len() >= MAX_MEMORY_DELIVERIES {
                let Some(old) = self.order.pop_front() else { break };
                self.by_key.remove(&old);
            }
            self.order.push_back(key.clone());
        }
        self.by_key.insert(key, d);
        Claim::New
    }

    fn sweep(&mut self, now_ms: i64) -> usize {
        let before = self.by_key.len();
        self.by_key.retain(|_, d| d.expires_at > now_ms);
        let by_key = &self.by_key;
        self.order.retain(|k| by_key.contains_key(k));
        before - self.by_key.len()
    }

    fn remove(&mut self, key: &(String, String)) {
        self.by_key.remove(key);
        self.order.retain(|k| k != key);
    }
}
/// How long a finished hook row is kept when nothing else says (24 h).
pub const DEFAULT_RETENTION_SECS: u64 = 86_400;

/// What a webhook task keeps (`expose.webhook.persist`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Persist {
    /// Status only: no body, no result, no error text.
    None,
    /// Status and the scrubbed result (and, with `expose_errors`, the scrubbed error).
    Result,
    /// Also the request body, so a restart can rerun the task.
    InputAndResult,
}

impl Persist {
    pub fn as_str(self) -> &'static str {
        match self {
            Persist::None => "none",
            Persist::Result => "result",
            Persist::InputAndResult => "input_and_result",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(Persist::None),
            "result" => Some(Persist::Result),
            "input_and_result" => Some(Persist::InputAndResult),
            _ => None,
        }
    }
}

/// Who started a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKind {
    /// `POST /api/agents/send` (or an MCP async call).
    Agent,
    /// A webhook route, with its persistence policy.
    Hook(Persist),
}

/// What a run needs, as persisted.  `Debug` redacts the caller's args and
/// the callback token.
#[derive(Clone, PartialEq)]
pub struct TaskInput {
    /// The agent path, or the webhook route for [`TaskKind::Hook`].
    pub agent: String,
    pub args: Map<String, Value>,
    pub result_step: Option<String>,
    pub callback: Option<(String, String)>,
    pub kind: TaskKind,
}

impl std::fmt::Debug for TaskInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskInput")
            .field("agent", &self.agent)
            .field("args", &format_args!("<{} redacted>", self.args.len()))
            .field("result_step", &self.result_step)
            .field("callback", &self.callback.as_ref().map(|(url, _)| (url, "<redacted>")))
            .field("kind", &self.kind)
            .finish()
    }
}

/// A task to resume after a restart.  `Debug` redacts the callback token.
#[derive(Clone, PartialEq)]
pub enum Recovered {
    /// It was working: run it again (this is start number `attempt`).
    Rerun { id: String, input: TaskInput, attempt: i64 },
    /// It finished, but its callback was never acknowledged: deliver `view`.
    Redeliver {
        id: String,
        url: String,
        token: String,
        view: Value,
    },
}

impl std::fmt::Debug for Recovered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Recovered::Rerun { id, input, attempt } => f
                .debug_struct("Rerun")
                .field("id", id)
                .field("input", input)
                .field("attempt", attempt)
                .finish(),
            Recovered::Redeliver { id, url, .. } => f
                .debug_struct("Redeliver")
                .field("id", id)
                .field("url", url)
                .field("token", &"<redacted>")
                .field("view", &"<redacted>")
                .finish(),
        }
    }
}

pub(crate) enum TaskStore {
    Memory(Mutex<Tasks>),
    Sqlite(Mutex<Connection>),
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS serve_task (
    id               TEXT PRIMARY KEY,
    agent            TEXT NOT NULL,
    args             TEXT NOT NULL,
    result_step      TEXT,
    callback_url     TEXT,
    callback_token   TEXT,
    state            TEXT NOT NULL CHECK (state IN ('working','completed','failed')),
    result           TEXT,
    error            TEXT,
    attempts         INTEGER NOT NULL DEFAULT 1,
    callback_done    INTEGER NOT NULL DEFAULT 0,
    created_at       INTEGER NOT NULL,
    updated_at       INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS serve_task_state ON serve_task(state, updated_at);
";

/// 9.x file (user_version 0) -> 2.
const MIGRATE_V2: &str = "
ALTER TABLE serve_task ADD COLUMN kind TEXT NOT NULL DEFAULT 'agent' CHECK (kind IN ('agent','hook'));
ALTER TABLE serve_task ADD COLUMN persist TEXT;
ALTER TABLE serve_task ADD COLUMN expires_at INTEGER;
ALTER TABLE serve_task ADD COLUMN timed_out INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS serve_task_expiry ON serve_task(expires_at) WHERE expires_at IS NOT NULL;
";

/// 2 -> 3: idempotency keys of webhook deliveries.
const MIGRATE_V3: &str = "
CREATE TABLE IF NOT EXISTS webhook_delivery (
    route        TEXT NOT NULL,
    key_sha256   TEXT NOT NULL,
    body_sha256  TEXT NOT NULL,
    task_id      TEXT NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('pending','done')),
    status       INTEGER,
    response     TEXT,
    created_at   INTEGER NOT NULL,
    expires_at   INTEGER NOT NULL,
    PRIMARY KEY (route, key_sha256)
);
CREATE INDEX IF NOT EXISTS webhook_delivery_expiry ON webhook_delivery(expires_at);
";

/// Bring the schema to [`SCHEMA_VERSION`], in one transaction.
fn migrate(conn: &mut Connection) -> Result<()> {
    // IMMEDIATE: the write lock first, then the version, so two processes
    // opening the same old file migrate it once.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        anyhow::bail!(
            "the task db has schema version {version}, newer than this noetl understands ({SCHEMA_VERSION}); use a newer noetl or another --task-db file"
        );
    }
    tx.execute_batch(SCHEMA).context("task db schema")?;
    if version < 2 {
        tx.execute_batch(MIGRATE_V2).context("task db migration to schema 2")?;
    }
    if version < 3 {
        tx.execute_batch(MIGRATE_V3).context("task db migration to schema 3")?;
    }
    if version < SCHEMA_VERSION {
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    }
    tx.commit()?;
    Ok(())
}

fn kind_of(kind: &str, persist: Option<&str>) -> TaskKind {
    match kind {
        // An unknown policy reads as the strictest.
        "hook" => TaskKind::Hook(persist.and_then(Persist::parse).unwrap_or(Persist::None)),
        _ => TaskKind::Agent,
    }
}

pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn row_state(state: &str, result: Option<String>, error: Option<String>) -> TaskState {
    match state {
        "completed" => TaskState::Completed(
            result
                .and_then(|r| serde_json::from_str(&r).ok())
                .unwrap_or(Value::Null),
        ),
        "failed" => TaskState::Failed(error.unwrap_or_default()),
        _ => TaskState::Working,
    }
}

impl TaskStore {
    pub fn memory() -> Self {
        TaskStore::Memory(Mutex::new(Tasks::default()))
    }

    /// Open (creating if needed) the SQLite store at `path`.
    pub fn open_sqlite(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
        }
        let existed = path.exists();
        let mut conn = Connection::open(path).with_context(|| format!("open task db {}", path.display()))?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        #[cfg(not(unix))]
        let _ = existed;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // FULL: a 202 for a task means the row is on disk.
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // Deleted rows (expired tasks, bodies) are overwritten, not left in
        // free pages.
        conn.pragma_update(None, "secure_delete", "ON")?;
        migrate(&mut conn)?;
        // A delivery still pending belonged to a run the previous process
        // lost: forget it, so the sender's retry runs again.
        conn.execute("DELETE FROM webhook_delivery WHERE state = 'pending'", [])?;
        let store = TaskStore::Sqlite(Mutex::new(conn));
        store.sweep(now())?;
        Ok(store)
    }

    /// Record a new working task.
    pub fn insert(&self, id: &str, input: &TaskInput) -> Result<()> {
        match self {
            TaskStore::Memory(m) => {
                m.lock().unwrap().insert(
                    id.to_string(),
                    Task {
                        agent: input.agent.clone(),
                        state: TaskState::Working,
                        kind: input.kind,
                        timed_out: false,
                        expires_at: None,
                    },
                );
                Ok(())
            }
            TaskStore::Sqlite(c) => {
                let t = now();
                let (url, token) = match &input.callback {
                    Some((u, k)) => (Some(u.as_str()), Some(k.as_str())),
                    None => (None, None),
                };
                // A hook task keeps its body only with `input_and_result`.
                let (kind, persist, args) = match input.kind {
                    TaskKind::Agent => ("agent", None, Value::Object(input.args.clone()).to_string()),
                    TaskKind::Hook(p) => (
                        "hook",
                        Some(p.as_str()),
                        if p == Persist::InputAndResult {
                            Value::Object(input.args.clone()).to_string()
                        } else {
                            "{}".to_string()
                        },
                    ),
                };
                c.lock().unwrap().execute(
                    "INSERT INTO serve_task (id, agent, args, result_step, callback_url, callback_token, state, created_at, updated_at, kind, persist)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'working', ?7, ?7, ?8, ?9)",
                    params![id, input.agent, args, input.result_step, url, token, t, kind, persist],
                )?;
                Ok(())
            }
        }
    }

    /// Record a task's final state.
    pub fn finish(&self, id: &str, agent: &str, state: TaskState) -> Result<()> {
        self.finish_until(id, agent, state, None)
    }

    /// Record a task's final state, kept until `expires_at` (unix ms) when
    /// given. The caller has already applied the task's [`Persist`] policy
    /// to `state`.
    pub fn finish_until(&self, id: &str, agent: &str, state: TaskState, expires_at: Option<i64>) -> Result<()> {
        match self {
            TaskStore::Memory(m) => {
                let mut tasks = m.lock().unwrap();
                tasks.sweep(now());
                let entry = tasks.by_id.entry(id.to_string()).or_insert(Task {
                    agent: agent.to_string(),
                    state: TaskState::Working,
                    kind: TaskKind::Agent,
                    timed_out: false,
                    expires_at: None,
                });
                entry.state = state;
                entry.expires_at = expires_at;
                Ok(())
            }
            TaskStore::Sqlite(c) => {
                let (s, result, error) = match &state {
                    TaskState::Working => ("working", None, None),
                    TaskState::Completed(v) => ("completed", Some(v.to_string()), None),
                    TaskState::Failed(e) => ("failed", None, Some(e.clone())),
                };
                let conn = c.lock().unwrap();
                let t = now();
                conn.execute(
                    "UPDATE serve_task SET state = ?2, result = ?3, error = ?4, updated_at = ?5, expires_at = ?6 WHERE id = ?1",
                    params![id, s, result, error, t, expires_at],
                )?;
                conn.execute(
                    "DELETE FROM serve_task WHERE expires_at IS NOT NULL AND expires_at <= ?1 AND state <> 'working'",
                    params![t],
                )?;
                // Retention: drop the oldest finished rows past the cap.
                conn.execute(
                    "DELETE FROM serve_task WHERE id IN (
                       SELECT id FROM serve_task WHERE state <> 'working'
                       ORDER BY updated_at ASC
                       LIMIT max(0, (SELECT count(*) FROM serve_task) - ?1))",
                    params![MAX_DURABLE_TASKS],
                )?;
                Ok(())
            }
        }
    }

    /// A sync webhook run outlived its timeout (its caller got a `504`).
    pub fn mark_timed_out(&self, id: &str) -> Result<()> {
        match self {
            TaskStore::Memory(m) => {
                if let Some(t) = m.lock().unwrap().by_id.get_mut(id) {
                    t.timed_out = true;
                }
            }
            TaskStore::Sqlite(c) => {
                c.lock()
                    .unwrap()
                    .execute("UPDATE serve_task SET timed_out = 1 WHERE id = ?1", params![id])?;
            }
        }
        Ok(())
    }

    /// Delete finished rows whose retention ended by `now_ms`; returns how many.
    pub fn sweep(&self, now_ms: i64) -> Result<usize> {
        match self {
            TaskStore::Memory(m) => {
                let mut tasks = m.lock().unwrap();
                Ok(tasks.sweep(now_ms) + tasks.deliveries.sweep(now_ms))
            }
            TaskStore::Sqlite(c) => {
                let conn = c.lock().unwrap();
                let tasks = conn.execute(
                    "DELETE FROM serve_task WHERE expires_at IS NOT NULL AND expires_at <= ?1 AND state <> 'working'",
                    params![now_ms],
                )?;
                let deliveries =
                    conn.execute("DELETE FROM webhook_delivery WHERE expires_at <= ?1", params![now_ms])?;
                Ok(tasks + deliveries)
            }
        }
    }

    /// Claim idempotency key `key_sha256` of `route` for a delivery that
    /// will run as `task_id`, remembered for `ttl_secs` from `now_ms`.
    pub fn claim_delivery(
        &self,
        route: &str,
        key_sha256: &str,
        body_sha256: &str,
        task_id: &str,
        ttl_secs: u64,
        now_ms: i64,
    ) -> Result<Claim> {
        let expires_at = now_ms.saturating_add(ttl_secs.saturating_mul(1000) as i64);
        match self {
            TaskStore::Memory(m) => Ok(m.lock().unwrap().deliveries.claim(
                (route.to_string(), key_sha256.to_string()),
                Delivery {
                    body_sha256: body_sha256.to_string(),
                    task_id: task_id.to_string(),
                    outcome: None,
                    expires_at,
                },
                now_ms,
            )),
            TaskStore::Sqlite(c) => {
                let conn = c.lock().unwrap();
                conn.execute(
                    "DELETE FROM webhook_delivery WHERE route = ?1 AND key_sha256 = ?2 AND expires_at <= ?3",
                    params![route, key_sha256, now_ms],
                )?;
                let inserted = conn.execute(
                    "INSERT INTO webhook_delivery (route, key_sha256, body_sha256, task_id, state, created_at, expires_at)
                     VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6) ON CONFLICT (route, key_sha256) DO NOTHING",
                    params![route, key_sha256, body_sha256, task_id, now_ms, expires_at],
                )?;
                if inserted == 1 {
                    return Ok(Claim::New);
                }
                let d = conn.query_row(
                    "SELECT body_sha256, task_id, state, status, response, expires_at FROM webhook_delivery
                     WHERE route = ?1 AND key_sha256 = ?2",
                    params![route, key_sha256],
                    |r| {
                        let done = r.get::<_, String>(2)? == "done";
                        let status: Option<i64> = r.get(3)?;
                        let response: Option<String> = r.get(4)?;
                        Ok(Delivery {
                            body_sha256: r.get(0)?,
                            task_id: r.get(1)?,
                            outcome: done.then(|| {
                                (
                                    status.and_then(|s| u16::try_from(s).ok()).unwrap_or(200),
                                    response.and_then(|t| serde_json::from_str(&t).ok()),
                                )
                            }),
                            expires_at: r.get(5)?,
                        })
                    },
                )?;
                Ok(Claim::Existing(d))
            }
        }
    }

    /// The delivery claimed by `task_id` finished: remember its answer,
    /// until `until_ms` at the latest when given.
    pub fn complete_delivery(
        &self,
        route: &str,
        key_sha256: &str,
        task_id: &str,
        status: u16,
        response: Option<&Value>,
        until_ms: Option<i64>,
    ) -> Result<()> {
        match self {
            TaskStore::Memory(m) => {
                let mut tasks = m.lock().unwrap();
                if let Some(d) = tasks
                    .deliveries
                    .by_key
                    .get_mut(&(route.to_string(), key_sha256.to_string()))
                    .filter(|d| d.task_id == task_id)
                {
                    d.outcome = Some((status, response.cloned()));
                    if let Some(u) = until_ms {
                        d.expires_at = d.expires_at.min(u);
                    }
                }
            }
            TaskStore::Sqlite(c) => {
                c.lock().unwrap().execute(
                    "UPDATE webhook_delivery SET state = 'done', status = ?4, response = ?5,
                     expires_at = MIN(expires_at, COALESCE(?6, expires_at))
                     WHERE route = ?1 AND key_sha256 = ?2 AND task_id = ?3",
                    params![
                        route,
                        key_sha256,
                        task_id,
                        status,
                        response.map(Value::to_string),
                        until_ms
                    ],
                )?;
            }
        }
        Ok(())
    }

    /// Forget the key claimed by `task_id` (its run failed): a retry runs again.
    pub fn release_delivery(&self, route: &str, key_sha256: &str, task_id: &str) -> Result<()> {
        match self {
            TaskStore::Memory(m) => {
                let mut tasks = m.lock().unwrap();
                let key = (route.to_string(), key_sha256.to_string());
                if tasks.deliveries.by_key.get(&key).is_some_and(|d| d.task_id == task_id) {
                    tasks.deliveries.remove(&key);
                }
            }
            TaskStore::Sqlite(c) => {
                c.lock().unwrap().execute(
                    "DELETE FROM webhook_delivery WHERE route = ?1 AND key_sha256 = ?2 AND task_id = ?3",
                    params![route, key_sha256, task_id],
                )?;
            }
        }
        Ok(())
    }

    pub fn callback_delivered(&self, id: &str) -> Result<()> {
        if let TaskStore::Sqlite(c) = self {
            c.lock()
                .unwrap()
                .execute("UPDATE serve_task SET callback_done = 1 WHERE id = ?1", params![id])?;
        }
        Ok(())
    }

    /// A task by id; an expired one (not yet swept) reads as gone.
    pub fn get(&self, id: &str) -> Result<Option<Task>> {
        let t = now();
        let task = match self {
            TaskStore::Memory(m) => m.lock().unwrap().by_id.get(id).cloned(),
            TaskStore::Sqlite(c) => c
                .lock()
                .unwrap()
                .query_row(
                    "SELECT agent, state, result, error, kind, persist, timed_out, expires_at FROM serve_task WHERE id = ?1",
                    params![id],
                    |r| {
                        Ok(Task {
                            agent: r.get(0)?,
                            state: row_state(&r.get::<_, String>(1)?, r.get(2)?, r.get(3)?),
                            kind: kind_of(&r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?.as_deref()),
                            timed_out: r.get::<_, i64>(6)? != 0,
                            expires_at: r.get(7)?,
                        })
                    },
                )
                .optional()?,
        };
        Ok(task.filter(|task| task.expires_at.is_none_or(|e| e > t)))
    }

    /// Start of a process: the tasks a previous process left unfinished.
    ///
    /// Working rows are claimed for a rerun (their attempt count goes up
    /// first, so a task that crashes the process every time stops after
    /// [`MAX_ATTEMPTS`]); rows past the limit are failed by name.
    pub fn recover(&self) -> Result<Vec<Recovered>> {
        let TaskStore::Sqlite(c) = self else {
            return Ok(Vec::new());
        };
        let conn = c.lock().unwrap();
        let t = now();
        // A hook task without its body cannot run again: failed by name, kept
        // for the default retention so a poll can still see why.
        conn.execute(
            "UPDATE serve_task SET state = 'failed', updated_at = ?1, expires_at = ?2,
               error = 'interrupted by a restart; the request body was not retained (persist: ' || coalesce(persist, 'none') || '), so it was not run again'
             WHERE state = 'working' AND kind = 'hook' AND coalesce(persist, 'none') <> 'input_and_result'",
            params![t, t + DEFAULT_RETENTION_SECS as i64 * 1000],
        )?;
        conn.execute(
            "UPDATE serve_task SET state = 'failed', updated_at = ?2,
               error = 'interrupted by a restart ' || attempts || ' time(s); not retried again (max ' || ?1 || ')',
               expires_at = CASE WHEN kind = 'hook' THEN ?3 ELSE expires_at END
             WHERE state = 'working' AND attempts >= ?1",
            params![MAX_ATTEMPTS, t, t + DEFAULT_RETENTION_SECS as i64 * 1000],
        )?;
        conn.execute(
            "UPDATE serve_task SET attempts = attempts + 1, updated_at = ?1 WHERE state = 'working'",
            params![t],
        )?;
        let mut out = Vec::new();
        let mut q = conn.prepare(
            "SELECT id, agent, args, result_step, callback_url, callback_token, attempts, kind, persist
             FROM serve_task WHERE state = 'working' ORDER BY created_at",
        )?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?,
                kind_of(&r.get::<_, String>(7)?, r.get::<_, Option<String>>(8)?.as_deref()),
            ))
        })?;
        for row in rows {
            let (id, agent, args, result_step, url, token, attempt, kind) = row?;
            let args = match serde_json::from_str::<Value>(&args) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            };
            out.push(Recovered::Rerun {
                id,
                input: TaskInput {
                    agent,
                    args,
                    result_step,
                    callback: url.zip(token),
                    kind,
                },
                attempt,
            });
        }
        drop(q);
        let mut q = conn.prepare(
            "SELECT id, agent, state, result, error, callback_url, callback_token
             FROM serve_task WHERE state <> 'working' AND callback_url IS NOT NULL AND callback_done = 0",
        )?;
        let rows = q.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        })?;
        for row in rows {
            let (id, agent, state, result, error, url, token) = row?;
            let task = Task {
                agent,
                state: row_state(&state, result, error),
                kind: TaskKind::Agent,
                timed_out: false,
                expires_at: None,
            };
            out.push(Recovered::Redeliver {
                view: super::task_view(&id, &task),
                id,
                url,
                token: token.unwrap_or_default(),
            });
        }
        Ok(out)
    }
}
