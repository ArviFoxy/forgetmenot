//! The statistics log.
//!
//! Append-only sqlite, written off the hot path: the hook handler hands a
//! record to a bounded channel and one writer thread inserts it. The channel
//! applies backpressure when it is full rather than dropping records, because a
//! missing row would be read later as "this memory was never delivered".
//!
//! A delivery row carries the scope the memory was printed under and the length
//! of the text printed for it, both as the renderer accounted them at the moment
//! the answer was sent. A row that carries null for either was written before
//! those columns existed, which is what "recorded before this was recorded"
//! means. The schema itself is [`SCHEMA`] and the queries over a span of time
//! are in [`queries`].
//!
//! The scope activation log is written by the same thread into tables of its
//! own, and read and pruned by [`activations`].

pub mod activations;
pub mod queries;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, params};
use rusqlite_migration::{M, Migrations};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

use crate::context::ContextKey;
use crate::store::{ScopeId, ScopeKind};

pub use activations::{ActivationLog, ActivationRecord, Activations};
pub use queries::{
    Bucket, DeliveryLogRow, Filter, HookEventLogRow, LogPage, LogQuery, SUMMARY_WINDOWS,
    SeriesPoint, SessionEventRow, SummaryRow, ToolCallLogRow, TriggerFireLogRow, Window, tokens_of,
};

/// How many records may be queued before senders wait.
pub const QUEUE_CAPACITY: usize = 4096;

/// What went wrong opening or reading the statistics database.
#[derive(Debug, thiserror::Error)]
pub enum StatsError {
    #[error("statistics database {path}: {source}")]
    Sqlite {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("statistics database {path}: the schema could not be brought up to date: {source}")]
    Migration {
        path: PathBuf,
        #[source]
        source: rusqlite_migration::Error,
    },
}

/// The decision an event was answered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// A tool call was stopped so a pinned memory could be read first.
    Deny,
    /// Context was attached to the answer.
    Context,
    /// Nothing was owed.
    None,
}

impl Decision {
    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Deny => "deny",
            Decision::Context => "context",
            Decision::None => "none",
        }
    }
}

/// One trigger that matched during an event.
#[derive(Clone, Debug)]
pub struct TriggerFire {
    pub scope_id: String,
    pub field: String,
    pub pattern: String,
    /// Whether this fire turned a scope on that was off before the event.
    pub activated_new: bool,
}

/// One scope turned off during an event because its `forget` rule was reached.
#[derive(Clone, Debug)]
pub struct ForgottenScope {
    pub scope_id: String,
    /// The rule that was reached: the context tokens since the last activation
    /// the scope's file declares.
    pub tokens_since_trigger: u64,
    /// The context size the event reported, at which the count was reached.
    pub tokens_at: u64,
}

/// One memory delivered during an event.
#[derive(Clone, Debug)]
pub struct Delivery {
    pub memory: String,
    /// `full` or `index`; for a retraction, the form it had been delivered in is
    /// not what matters, so `index` and `full` are both written as `none`.
    pub form: String,
    /// `new`, `changed`, `stale`, `shrunk` or `retracted`.
    pub reason: String,
    /// The scope whose section this memory was printed in, empty for a row that
    /// printed nothing: a withdrawal, or a memory that only shrank.
    pub scope: String,
    /// UTF-16 units of the text printed for this memory, zero when nothing was
    /// printed.
    pub chars: u64,
    /// Bytes of the same text, which is the raw log's own unit.
    pub bytes: u64,
}

/// One hook event and everything it produced.
#[derive(Clone, Debug)]
pub struct HookEventRecord {
    pub ts: DateTime<Utc>,
    pub machine: String,
    pub session_id: String,
    pub agent: String,
    pub event: String,
    pub context_tokens: Option<u64>,
    /// UTF-16 units of the whole answer, zero when the event was answered with
    /// nothing.
    pub answer_chars: u64,
    pub latency_us: u64,
    pub decision: Decision,
    pub triggers: Vec<TriggerFire>,
    pub forgotten: Vec<ForgottenScope>,
    pub deliveries: Vec<Delivery>,
    /// The scopes this event turned on, for the activation log; empty when the
    /// log is off.
    pub activations: Activations,
}

/// One MCP tool call.
#[derive(Clone, Debug)]
pub struct ToolCallRecord {
    pub ts: DateTime<Utc>,
    pub tool: String,
    pub session_key: String,
    pub memory: Option<String>,
    pub scope: Option<String>,
    pub ok: bool,
}

/// What the writer thread receives.
enum Record {
    Hook(Box<HookEventRecord>),
    ToolCall(Box<ToolCallRecord>),
    Activations(Box<ActivationRecord>),
    /// Delete the activation log's entries recorded before this instant.
    PruneActivations(DateTime<Utc>),
    /// Answered once everything queued before it has been inserted.
    Flush(oneshot::Sender<()>),
}

/// The handle every writer of statistics holds.
#[derive(Clone)]
pub struct StatsWriter {
    sender: mpsc::Sender<Record>,
}

impl StatsWriter {
    /// Open the database at `path`, create its schema if needed and start the
    /// writer thread.
    ///
    /// The thread owns the connection, so no sqlite handle is ever held across
    /// an await; it ends when the last `StatsWriter` is dropped.
    pub fn open(path: &Path) -> Result<Self, StatsError> {
        let connection = open_connection(path)?;
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        std::thread::Builder::new()
            .name("forgetmenot-stats".to_string())
            .spawn(move || write_records(connection, receiver))
            .map_err(|error| StatsError::Sqlite {
                path: path.to_path_buf(),
                source: rusqlite::Error::ToSqlConversionFailure(Box::new(error)),
            })?;
        Ok(Self { sender })
    }

    /// Queue one hook event. Waits when the queue is full; records are never
    /// dropped.
    pub async fn record_hook_event(&self, record: HookEventRecord) {
        let _ = self.sender.send(Record::Hook(Box::new(record))).await;
    }

    /// Queue one tool call.
    pub async fn record_tool_call(&self, record: ToolCallRecord) {
        let _ = self.sender.send(Record::ToolCall(Box::new(record))).await;
    }

    /// Queue the activation entries of a step that is not a hook event.
    pub(crate) async fn record_activations(&self, record: ActivationRecord) {
        let _ = self
            .sender
            .send(Record::Activations(Box::new(record)))
            .await;
    }

    /// Queue the deletion of the activation entries recorded before `cutoff`,
    /// and of the texts only they named. Returns once it is queued, not once it
    /// is done.
    pub async fn prune_activations(&self, cutoff: DateTime<Utc>) {
        let _ = self.sender.send(Record::PruneActivations(cutoff)).await;
    }

    /// Wait until everything queued so far has been written.
    pub async fn flush(&self) {
        let (sender, receiver) = oneshot::channel();
        if self.sender.send(Record::Flush(sender)).await.is_ok() {
            let _ = receiver.await;
        }
    }
}

/// Run `query` against the log at `path`, with everything `writer` has queued
/// written first.
///
/// The flush is what makes an answer cover the requests answered before it: the
/// statistics are written off the hot path, so without it a reader can miss the
/// event it was opened to look at. sqlite is a blocking API, so the query itself
/// does not run on an async worker.
pub async fn read<Answer: Send + 'static>(
    writer: &StatsWriter,
    path: &Path,
    query: impl FnOnce(&StatsReader) -> Result<Answer, StatsError> + Send + 'static,
) -> Result<Answer, StatsError> {
    writer.flush().await;
    let path = path.to_path_buf();
    match tokio::task::spawn_blocking({
        let path = path.clone();
        move || query(&StatsReader::open(&path)?)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => Err(StatsError::Sqlite {
            path,
            source: rusqlite::Error::ToSqlConversionFailure(Box::new(std::io::Error::other(error))),
        }),
    }
}

/// Reads the statistics database: the aggregates the JSON API and
/// `forgetmenot stats` report, and the counts the tests of the write path need.
pub struct StatsReader {
    connection: Connection,
    /// Named in every error, so a failure says which database it came from.
    path: PathBuf,
}

impl StatsReader {
    pub fn open(path: &Path) -> Result<Self, StatsError> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|source| StatsError::Sqlite {
                path: path.to_path_buf(),
                source,
            })?;
        Ok(Self {
            connection,
            path: path.to_path_buf(),
        })
    }

    /// The number of rows in one of the statistics tables.
    pub fn count_rows(&self, table: Table) -> u64 {
        self.count(
            &format!("SELECT count(*) FROM {}", table.as_str()),
            params![],
        )
    }

    /// The number of deliveries recorded with this form and reason.
    pub fn count_deliveries(&self, form: &str, reason: &str) -> u64 {
        self.count(
            "SELECT count(*) FROM deliveries WHERE form = ?1 AND reason = ?2",
            params![form, reason],
        )
    }

    /// The number of trigger fires recorded as turning a scope on, or as firing
    /// for a scope that was already on.
    pub fn count_trigger_fires(&self, activated_new: bool) -> u64 {
        self.count(
            "SELECT count(*) FROM trigger_fires WHERE activated_new = ?1",
            params![i64::from(activated_new)],
        )
    }

    /// The decisions recorded, oldest first.
    pub fn decisions(&self) -> Vec<String> {
        let mut statement = self
            .connection
            .prepare("SELECT decision FROM hook_events ORDER BY id")
            .expect("the query compiles");
        let rows = statement
            .query_map(params![], |row| row.get::<_, String>(0))
            .expect("the query runs");
        rows.map(|row| row.expect("a decision is text")).collect()
    }

    fn count(&self, query: &str, parameters: &[&dyn rusqlite::ToSql]) -> u64 {
        self.connection
            .query_row(query, parameters, |row| row.get::<_, i64>(0))
            .map(|count| count as u64)
            .unwrap_or_else(|error| panic!("{query}: {error}"))
    }

    /// The open handle, for the queries in [`queries`].
    pub(crate) fn connection(&self) -> &Connection {
        &self.connection
    }

    pub(crate) fn failed(&self, source: rusqlite::Error) -> StatsError {
        StatsError::Sqlite {
            path: self.path.clone(),
            source,
        }
    }
}

// ---------------------------------------------------------------------------
// Aggregates: what the statistics API and `forgetmenot stats` report.
// ---------------------------------------------------------------------------

/// Prefix of the `reason` of a delivery row that withdrew a memory instead of
/// showing it; what follows is why it was withdrawn.
pub const RETRACTED_PREFIX: &str = "retracted:";

/// The `reason` of a delivery row for a memory whose new version only removed
/// lines from what the context had already been given, or is a pinned memory
/// with the same text, so nothing was sent.
pub const SHRUNK_REASON: &str = "shrunk";

/// The tool whose calls count as a memory fetched in full by the model.
pub const MEMORY_GET_TOOL: &str = "memory_get";

/// What was delivered for one memory.
///
/// An index line and a full body are counted in separate columns and never
/// added together: they cost different amounts of context and answer different
/// questions, so one number covering both would say nothing about either.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MemoryStatsRow {
    pub memory: String,
    /// Times this memory was named in an index line.
    pub shown_index: u64,
    /// Times the whole body was delivered because the memory was new here.
    pub shown_full_new: u64,
    /// Times the whole body was delivered because the store held a new version.
    pub shown_full_changed: u64,
    /// Times the whole body was delivered again because the context had grown
    /// past the stale threshold.
    pub shown_full_stale: u64,
    /// Times the model fetched the whole body itself, through the tool.
    pub fetched_full: u64,
    /// Times a new version was not delivered because it only removed lines from
    /// the text the context already held. Not a delivery: nothing was sent.
    pub shrunk: u64,
    /// Times this memory was withdrawn from a context.
    pub retracted: u64,
    /// UTF-16 units of the text delivered for this memory, over every delivery
    /// of it in the window.
    pub chars: u64,
    /// When this memory was last delivered in any form, as the log wrote it.
    pub last_shown: Option<String>,
}

impl MemoryStatsRow {
    fn empty(memory: String) -> Self {
        Self {
            memory,
            shown_index: 0,
            shown_full_new: 0,
            shown_full_changed: 0,
            shown_full_stale: 0,
            fetched_full: 0,
            shrunk: 0,
            retracted: 0,
            chars: 0,
            last_shown: None,
        }
    }
}

/// What one trigger pattern did.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TriggerStatsRow {
    pub scope_id: String,
    pub field: String,
    pub pattern: String,
    /// Times this pattern matched.
    pub fires: u64,
    /// Times matching turned the scope on rather than finding it already on.
    pub new_activations: u64,
    /// The fraction of the fires whose event stopped a tool call.
    pub deny_share: f64,
}

/// What one scope did, and where it is in force now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ScopeStatsRow {
    pub scope_id: String,
    /// Times a trigger turned this scope on in a context it was off in.
    pub activations: u64,
    /// Times this scope turned itself off because its `forget` rule was reached.
    pub forgettings: u64,
    /// UTF-16 units printed in this scope's sections over the window.
    pub chars: u64,
    /// Events that printed a section for this scope.
    pub deliveries: u64,
    /// Live contexts working in this scope; this is the registry's answer, not
    /// the log's.
    pub live_contexts: u64,
}

/// Stopped tool calls on one day, against every event of that day.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DenyDayRow {
    /// The day in UTC, as `YYYY-MM-DD`.
    pub day: String,
    pub denies: u64,
    pub events: u64,
}

/// How long the server took to answer the events of one name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LatencyRow {
    pub event: String,
    pub count: u64,
    pub p50_us: u64,
    pub p90_us: u64,
    pub p99_us: u64,
    pub max_us: u64,
}

/// One delivery of one memory, as the log wrote it, with the event it belongs
/// to.
///
/// A row per event rather than per memory, so what a memory cost one context
/// over a session can be read back in the order it happened; the counts over the
/// whole log are [`MemoryStatsRow`]'s.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MemoryDeliveryRow {
    /// When the event was answered, as the log wrote it.
    pub ts: String,
    /// `<machine>/<session-id>[/<agent-id>]`, the key the MCP tools take.
    pub session_key: String,
    /// The hook event this delivery was made at.
    pub event: String,
    /// `full` or `index`, and `none` for a withdrawal.
    pub form: String,
    /// `new`, `changed`, `stale`, [`SHRUNK_REASON`], or [`RETRACTED_PREFIX`]
    /// and why it was withdrawn.
    pub reason: String,
    /// The scope this memory was printed under, `None` for a row written before
    /// the column existed and empty for a row that printed nothing.
    pub scope: Option<String>,
    /// UTF-16 units printed for this memory at this event.
    pub chars: u64,
    pub bytes: u64,
}

/// What one session was given, with the two forms' bytes kept apart.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionStatsRow {
    /// `<machine>/<session-id>`, the main context's key, which is the key the
    /// MCP tools take for the session.
    pub session_key: String,
    pub bytes_full: u64,
    pub bytes_index: u64,
    /// UTF-16 units delivered into this session over the window, both forms
    /// together, which is what it cost the model to be told them.
    pub chars: u64,
    /// The context size Claude Code reported at the last event of the main
    /// context in the window; `None` when no event of it carried one.
    ///
    /// The main context's own size however the subagents are counted: a
    /// subagent is a separate conversation with a size of its own, and sizes
    /// are levels rather than costs, so they are never read as one number.
    pub last_context_tokens: Option<u64>,
}

impl StatsReader {
    /// What was delivered for each memory, by form and reason, one row per
    /// memory that was ever delivered or fetched in the window, sorted by
    /// memory.
    pub fn memory_stats(&self, filter: &Filter) -> Result<Vec<MemoryStatsRow>, StatsError> {
        let mut rows: BTreeMap<String, MemoryStatsRow> = BTreeMap::new();

        let (clause, values) = filter.clause(true);
        let deliveries = self.rows(
            &format!(
                "SELECT deliveries.memory, deliveries.form, deliveries.reason, hook_events.ts,
                        coalesce(deliveries.chars, 0)
                 FROM deliveries JOIN hook_events ON hook_events.id = deliveries.event_id{clause}"
            ),
            &queries::parameters(&values),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )?;
        for (memory, form, reason, ts, chars) in deliveries {
            let row = rows
                .entry(memory.clone())
                .or_insert_with(|| MemoryStatsRow::empty(memory));
            row.chars += chars.max(0) as u64;
            // A shrunk row is counted before the form is read, because nothing
            // was shown in that form: counting it as one would inflate the
            // deliveries this memory is reported to have cost.
            if reason == SHRUNK_REASON {
                row.shrunk += 1;
                continue;
            }
            if reason.starts_with(RETRACTED_PREFIX) {
                row.retracted += 1;
            } else {
                match (form.as_str(), reason.as_str()) {
                    ("index", _) => row.shown_index += 1,
                    ("full", "new") => row.shown_full_new += 1,
                    ("full", "changed") => row.shown_full_changed += 1,
                    ("full", "stale") => row.shown_full_stale += 1,
                    _ => {}
                }
            }
            keep_newest(&mut row.last_shown, ts);
        }
        let (tool_clause, mut tool_values) = filter.tool_call_clause();
        let joiner = match tool_clause.is_empty() {
            true => " WHERE ",
            false => " AND ",
        };
        tool_values.push(rusqlite::types::Value::Text(MEMORY_GET_TOOL.to_string()));
        let fetches = self.rows(
            &format!(
                "SELECT tool_calls.memory, count(*) FROM tool_calls{tool_clause}{joiner}
                 tool_calls.tool = ? AND tool_calls.memory IS NOT NULL
                 GROUP BY tool_calls.memory"
            ),
            &queries::parameters(&tool_values),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        // A memory the model only ever fetched itself was never delivered, so it
        // has no delivery row; it still belongs in the report.
        for (memory, count) in fetches {
            rows.entry(memory.clone())
                .or_insert_with(|| MemoryStatsRow::empty(memory))
                .fetched_full = count.max(0) as u64;
        }
        Ok(rows.into_values().collect())
    }

    /// Every delivery recorded for one memory, oldest first.
    ///
    /// The log as it was written, one row per event that delivered, withdrew or
    /// skipped this memory, so an order and a repeat are visible where the
    /// counts of [`StatsReader::memory_stats`] are not.
    pub fn deliveries_of(&self, memory: &str) -> Result<Vec<MemoryDeliveryRow>, StatsError> {
        let memory = rusqlite::types::Value::Text(memory.to_string());
        self.rows(
            "SELECT hook_events.ts, hook_events.machine, hook_events.session_id,
                    hook_events.agent, hook_events.event,
                    deliveries.form, deliveries.reason,
                    deliveries.scope, coalesce(deliveries.chars, 0), deliveries.bytes
             FROM deliveries JOIN hook_events ON hook_events.id = deliveries.event_id
             WHERE deliveries.memory = ?
             ORDER BY deliveries.rowid",
            &queries::parameters(std::slice::from_ref(&memory)),
            |row| {
                Ok(MemoryDeliveryRow {
                    ts: row.get(0)?,
                    // The constructor prints the agent only when there is a
                    // subagent to name, which is the form the MCP tools take.
                    session_key: ContextKey::subagent(
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                    )
                    .to_string(),
                    event: row.get(4)?,
                    form: row.get(5)?,
                    reason: row.get(6)?,
                    scope: row.get(7)?,
                    chars: row.get::<_, i64>(8)?.max(0) as u64,
                    bytes: row.get::<_, i64>(9)?.max(0) as u64,
                })
            },
        )
    }

    /// What each trigger pattern did in the window, sorted by scope, field and
    /// pattern.
    pub fn trigger_stats(&self, filter: &Filter) -> Result<Vec<TriggerStatsRow>, StatsError> {
        let (clause, mut values) = filter.clause(false);
        let mut clause = clause;
        if let Some(scope) = &filter.scope {
            let joiner = match clause.is_empty() {
                true => " WHERE ",
                false => " AND ",
            };
            clause = format!("{clause}{joiner}trigger_fires.scope_id = ?");
            values.push(rusqlite::types::Value::Text(scope.clone()));
        }
        self.rows(
            &format!(
                "SELECT trigger_fires.scope_id, trigger_fires.field, trigger_fires.pattern,
                        count(*),
                        sum(trigger_fires.activated_new),
                        sum(CASE WHEN hook_events.decision = 'deny' THEN 1 ELSE 0 END)
                 FROM trigger_fires
                 JOIN hook_events ON hook_events.id = trigger_fires.event_id{clause}
                 GROUP BY trigger_fires.scope_id, trigger_fires.field, trigger_fires.pattern
                 ORDER BY trigger_fires.scope_id, trigger_fires.field, trigger_fires.pattern"
            ),
            &queries::parameters(&values),
            |row| {
                let fires = row.get::<_, i64>(3)?.max(0) as u64;
                let denies = row.get::<_, i64>(5)?.max(0) as u64;
                Ok(TriggerStatsRow {
                    scope_id: row.get(0)?,
                    field: row.get(1)?,
                    pattern: row.get(2)?,
                    fires,
                    new_activations: row.get::<_, i64>(4)?.max(0) as u64,
                    // A pattern that never fired has no share of anything.
                    deny_share: if fires == 0 {
                        0.0
                    } else {
                        denies as f64 / fires as f64
                    },
                })
            },
        )
    }

    /// What each scope did in the window, what its sections cost, and how many
    /// live contexts work in it.
    ///
    /// A row is a scope of `existing` or a scope with a delivery, an activation
    /// or a forgetting inside the window. `existing` is the scopes the index
    /// lists and `active_sets` the active scope set of every live context, both
    /// of which only a running server knows: they are the store's and the
    /// registry's state, not the log's. An active set raises the live-context
    /// count of the rows that are there and adds none, so an id a context still
    /// names after the scope was deleted is not a row.
    pub fn scope_stats(
        &self,
        filter: &Filter,
        active_sets: &[BTreeSet<ScopeId>],
        existing: &BTreeSet<ScopeId>,
    ) -> Result<Vec<ScopeStatsRow>, StatsError> {
        /// The row of one scope, added with nothing counted yet if absent.
        fn row_for<'a>(
            rows: &'a mut BTreeMap<String, ScopeStatsRow>,
            scope_id: &str,
        ) -> &'a mut ScopeStatsRow {
            rows.entry(scope_id.to_string())
                .or_insert_with(|| ScopeStatsRow {
                    scope_id: scope_id.to_string(),
                    activations: 0,
                    forgettings: 0,
                    chars: 0,
                    deliveries: 0,
                    live_contexts: 0,
                })
        }

        let mut rows: BTreeMap<String, ScopeStatsRow> = BTreeMap::new();
        let (clause, values) = filter.clause(false);
        let joiner = match clause.is_empty() {
            true => " WHERE ",
            false => " AND ",
        };
        let activations = self.rows(
            &format!(
                "SELECT trigger_fires.scope_id, count(*) FROM trigger_fires
                 JOIN hook_events ON hook_events.id = trigger_fires.event_id{clause}{joiner}
                 trigger_fires.activated_new = 1
                 GROUP BY trigger_fires.scope_id"
            ),
            &queries::parameters(&values),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        for (scope_id, count) in activations {
            row_for(&mut rows, &scope_id).activations = count.max(0) as u64;
        }
        let forgettings = self.rows(
            &format!(
                "SELECT scope_forgettings.scope_id, count(*) FROM scope_forgettings
                 JOIN hook_events ON hook_events.id = scope_forgettings.event_id{clause}
                 GROUP BY scope_forgettings.scope_id"
            ),
            &queries::parameters(&values),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )?;
        for (scope_id, count) in forgettings {
            row_for(&mut rows, &scope_id).forgettings = count.max(0) as u64;
        }
        // What a scope cost is the length of its own sections, as they were
        // measured when the answer was sent.
        let delivered = self.rows(
            &format!(
                "SELECT deliveries.scope,
                        coalesce(sum(deliveries.chars), 0),
                        count(DISTINCT deliveries.event_id)
                 FROM deliveries JOIN hook_events ON hook_events.id = deliveries.event_id{clause}\
                 {joiner}deliveries.scope IS NOT NULL AND deliveries.scope != ''
                 GROUP BY deliveries.scope"
            ),
            &queries::parameters(&values),
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?;
        for (scope_id, chars, events) in delivered {
            let row = row_for(&mut rows, &scope_id);
            row.chars = chars.max(0) as u64;
            row.deliveries = events.max(0) as u64;
        }
        // A scope that exists has a row whatever the window holds, so a scope
        // nothing happened to in this window is still on the page.
        for scope in existing {
            row_for(&mut rows, scope.as_str());
        }
        // There is one session scope per session, so an empty one is a row that
        // says only that a session existed. A session scope earns its row by
        // having delivered, activated or been forgotten inside the window;
        // global, machine and file scopes are listed whether or not they moved,
        // because each of those is one line the reader chose to have.
        rows.retain(|scope_id, row| {
            ScopeId::new(scope_id.clone()).kind() != ScopeKind::Session
                || row.deliveries > 0
                || row.activations > 0
                || row.forgettings > 0
        });
        // A scope can be live without ever having been activated by a trigger:
        // the implicit scopes are, and so is one a scope implies.
        for active in active_sets {
            for scope in active {
                if let Some(row) = rows.get_mut(scope.as_str()) {
                    row.live_contexts += 1;
                }
            }
        }
        if let Some(scope) = &filter.scope {
            rows.retain(|scope_id, _| scope_id == scope);
        }
        Ok(rows.into_values().collect())
    }

    /// Stopped tool calls per day, against the events of that day, oldest first.
    pub fn deny_days(&self) -> Result<Vec<DenyDayRow>, StatsError> {
        // Timestamps are written as RFC 3339 in UTC, so the first ten characters
        // are the UTC date.
        self.rows(
            "SELECT substr(ts, 1, 10) AS day,
                    sum(CASE WHEN decision = 'deny' THEN 1 ELSE 0 END),
                    count(*)
             FROM hook_events
             GROUP BY day
             ORDER BY day",
            &[],
            |row| {
                Ok(DenyDayRow {
                    day: row.get(0)?,
                    denies: row.get::<_, i64>(1)?.max(0) as u64,
                    events: row.get::<_, i64>(2)?.max(0) as u64,
                })
            },
        )
    }

    /// How long events of each name took, sorted by event name.
    ///
    /// The percentiles are nearest-rank over the recorded latencies, computed
    /// here rather than in sqlite: the log is small enough to sort, and
    /// nearest-rank is then the same arithmetic wherever it is reported.
    pub fn latency(&self) -> Result<Vec<LatencyRow>, StatsError> {
        let measurements = self.rows("SELECT event, latency_us FROM hook_events", &[], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut by_event: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        for (event, latency) in measurements {
            by_event
                .entry(event)
                .or_default()
                .push(latency.max(0) as u64);
        }
        Ok(by_event
            .into_iter()
            .map(|(event, mut latencies)| {
                latencies.sort_unstable();
                LatencyRow {
                    event,
                    count: latencies.len() as u64,
                    p50_us: nearest_rank(&latencies, 50),
                    p90_us: nearest_rank(&latencies, 90),
                    p99_us: nearest_rank(&latencies, 99),
                    max_us: latencies.last().copied().unwrap_or(0),
                }
            })
            .collect())
    }

    /// Every machine that sent an event, sorted.
    ///
    /// The log is the only record of a machine whose sessions the running server
    /// no longer holds, which is why the machine list is not read from the
    /// context registry alone.
    pub fn machines(&self) -> Result<Vec<String>, StatsError> {
        self.rows(
            "SELECT DISTINCT machine FROM hook_events ORDER BY machine",
            &[],
            |row| row.get::<_, String>(0),
        )
    }

    /// What each session was delivered in the window and the context size its
    /// main context's last event there reported, sorted by session key.
    ///
    /// One row per session, keyed by its main context: a subagent is never a
    /// row of its own, and `filter.include_subagents` decides whether what was
    /// delivered into a session's subagents is counted into the session's row
    /// or left out of the report.
    ///
    /// Every session the window holds an event of has a row, whether or not
    /// anything was delivered into it: a session that was answered with nothing
    /// still has a context size worth seeing beside the zero.
    pub fn session_stats(&self, filter: &Filter) -> Result<Vec<SessionStatsRow>, StatsError> {
        let mut rows: BTreeMap<String, SessionStatsRow> = BTreeMap::new();
        let row_for = |rows: &mut BTreeMap<String, SessionStatsRow>, key: String| {
            rows.entry(key.clone()).or_insert(SessionStatsRow {
                session_key: key,
                bytes_full: 0,
                bytes_index: 0,
                chars: 0,
                last_context_tokens: None,
            });
        };

        let (clause, values) = filter.clause(true);
        // The `agent` column is left out of the grouping, so the rows a session
        // and its subagents wrote fall into one group; which of them the filter
        // let through is what the flag decided.
        let groups = self.rows(
            &format!(
                "SELECT hook_events.machine, hook_events.session_id,
                        deliveries.form, sum(deliveries.bytes),
                        coalesce(sum(deliveries.chars), 0)
                 FROM deliveries JOIN hook_events ON hook_events.id = deliveries.event_id{clause}
                 GROUP BY hook_events.machine, hook_events.session_id, deliveries.form"
            ),
            &queries::parameters(&values),
            |row| {
                Ok((
                    ContextKey::main(row.get::<_, String>(0)?, row.get::<_, String>(1)?)
                        .to_string(),
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )?;
        for (session_key, form, bytes, chars) in groups {
            row_for(&mut rows, session_key.clone());
            let row = rows.get_mut(&session_key).expect("the row was just added");
            row.chars += chars.max(0) as u64;
            let bytes = bytes.max(0) as u64;
            match form.as_str() {
                "full" => row.bytes_full += bytes,
                "index" => row.bytes_index += bytes,
                // A withdrawal carries no content, so it carries no bytes.
                _ => {}
            }
        }

        // The size is the main context's own, so this query reads the main
        // agent's events whatever the report counts.
        let main_only = Filter {
            include_subagents: false,
            ..filter.clone()
        };
        let (clause, values) = main_only.clause(false);
        let sizes = self.rows(
            &format!(
                "SELECT hook_events.machine, hook_events.session_id,
                        hook_events.context_tokens
                 FROM hook_events{clause}
                 ORDER BY hook_events.id"
            ),
            &queries::parameters(&values),
            |row| {
                Ok((
                    ContextKey::main(row.get::<_, String>(0)?, row.get::<_, String>(1)?)
                        .to_string(),
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )?;
        // Oldest first, so the last event that carried a size is the one left.
        for (session_key, tokens) in sizes {
            row_for(&mut rows, session_key.clone());
            if let Some(tokens) = tokens {
                rows.get_mut(&session_key)
                    .expect("the row was just added")
                    .last_context_tokens = Some(tokens.max(0) as u64);
            }
        }
        Ok(rows.into_values().collect())
    }
}

/// Keep whichever of the two timestamps is the later one.
fn keep_newest(current: &mut Option<String>, candidate: String) {
    let replace = match current.as_deref() {
        None => true,
        Some(kept) => instant_of(&candidate) > instant_of(kept),
    };
    if replace {
        *current = Some(candidate);
    }
}

/// A recorded timestamp as an instant. A timestamp that cannot be read sorts
/// before every readable one, so it is never reported as the newest.
fn instant_of(text: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|instant| instant.with_timezone(&Utc))
}

/// The nearest-rank percentile of a sorted slice: the value at rank
/// `ceil(percentile * n / 100)`, counting from one.
///
/// Zero for an empty slice, which has no percentile to report.
fn nearest_rank(sorted: &[u64], percentile: u64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (percentile * sorted.len() as u64)
        .div_ceil(100)
        .clamp(1, sorted.len() as u64);
    sorted[rank as usize - 1]
}

/// The units above bytes, 1024 apart, the way a file manager counts them.
const UNITS_ABOVE_BYTES: [&str; 3] = ["KB", "MB", "GB"];

/// A byte count in the unit that fits it: a plain count below 1024, then one
/// decimal in KB, MB or GB (`24.6 KB`, `1.2 MB`). A count that would print as
/// `1024.0` of a unit moves up to the next one, so far as GB.
pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut scaled = bytes as f64 / 1024.0;
    let mut unit = 0;
    let mut tenths = (scaled * 10.0).round() as u64;
    while tenths >= 10_240 && unit + 1 < UNITS_ABOVE_BYTES.len() {
        scaled /= 1024.0;
        unit += 1;
        tenths = (scaled * 10.0).round() as u64;
    }
    format!(
        "{}.{} {}",
        tenths / 10,
        tenths % 10,
        UNITS_ABOVE_BYTES[unit]
    )
}

/// The tables of the statistics database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    HookEvents,
    TriggerFires,
    ScopeForgettings,
    Deliveries,
    ToolCalls,
    ScopeActivations,
    ActivationMessages,
}

impl Table {
    pub fn as_str(self) -> &'static str {
        match self {
            Table::HookEvents => "hook_events",
            Table::TriggerFires => "trigger_fires",
            Table::ScopeForgettings => "scope_forgettings",
            Table::Deliveries => "deliveries",
            Table::ToolCalls => "tool_calls",
            Table::ScopeActivations => "scope_activations",
            Table::ActivationMessages => "activation_messages",
        }
    }
}

/// The schema, one entry per version of it, applied through sqlite's own
/// `user_version`.
///
/// Version 1 is the schema the statistics began with, created in one step. A
/// database that carries its tables and still reports `user_version` 0 was
/// created by a bootstrap that recorded no version, and its shape is version
/// 1's; [`stamp_existing_schema`] stamps it at that version before the
/// migrations run, so it is adopted rather than created a second time and the
/// later versions are applied to it. A change to the schema is one more entry
/// here and nothing else.
///
/// Version 2 adds the scope activation log: `scope_activations`, one row per
/// scope that came on in a context, and `activation_messages`, the texts the
/// trigger rows among them were found in. What is particular to one kind of
/// trigger is JSON in `trigger` and `evidence`; see [`activations`].
///
/// Version 3 drops `deliveries.kind`, which repeated what `form` already says:
/// whether the memory was delivered in full or as its index line.
const SCHEMA: &[M<'static>] = &[
    M::up(
        "CREATE TABLE hook_events (
         id INTEGER PRIMARY KEY,
         ts TEXT NOT NULL,
         machine TEXT NOT NULL,
         session_id TEXT NOT NULL,
         agent TEXT NOT NULL,
         event TEXT NOT NULL,
         context_tokens INTEGER,
         latency_us INTEGER NOT NULL,
         decision TEXT NOT NULL,
         answer_chars INTEGER
     );
     CREATE TABLE trigger_fires (
         event_id INTEGER NOT NULL,
         scope_id TEXT NOT NULL,
         field TEXT NOT NULL,
         pattern TEXT NOT NULL,
         activated_new INTEGER NOT NULL
     );
     CREATE TABLE scope_forgettings (
         event_id INTEGER NOT NULL,
         scope_id TEXT NOT NULL,
         tokens_since_trigger INTEGER NOT NULL,
         tokens_at INTEGER NOT NULL
     );
     CREATE TABLE deliveries (
         event_id INTEGER NOT NULL,
         memory TEXT NOT NULL,
         kind TEXT NOT NULL,
         form TEXT NOT NULL,
         reason TEXT NOT NULL,
         bytes INTEGER NOT NULL,
         scope TEXT,
         chars INTEGER
     );
     CREATE TABLE tool_calls (
         id INTEGER PRIMARY KEY,
         ts TEXT NOT NULL,
         tool TEXT NOT NULL,
         session_key TEXT NOT NULL,
         memory TEXT,
         scope TEXT,
         ok INTEGER NOT NULL
     );
     CREATE INDEX trigger_fires_event ON trigger_fires (event_id);
     CREATE INDEX scope_forgettings_event ON scope_forgettings (event_id);
     CREATE INDEX deliveries_event ON deliveries (event_id);
     CREATE INDEX deliveries_memory ON deliveries (memory);
     CREATE INDEX tool_calls_tool ON tool_calls (tool, memory);",
    ),
    M::up(
        "CREATE TABLE activation_messages (
         id INTEGER PRIMARY KEY,
         text TEXT NOT NULL,
         chars INTEGER NOT NULL
     );
     CREATE TABLE scope_activations (
         id INTEGER PRIMARY KEY,
         ts TEXT NOT NULL,
         machine TEXT NOT NULL,
         session_id TEXT NOT NULL,
         agent TEXT NOT NULL,
         scope_id TEXT NOT NULL,
         cause TEXT NOT NULL,
         trigger_kind TEXT,
         trigger TEXT,
         scope_version TEXT,
         field TEXT,
         evidence TEXT,
         message_id INTEGER REFERENCES activation_messages (id),
         cause_scope TEXT,
         cause_entry_id INTEGER,
         cause_context TEXT
     );
     CREATE INDEX scope_activations_session ON scope_activations (session_id, scope_id, ts);
     CREATE INDEX scope_activations_ts ON scope_activations (ts);
     CREATE INDEX scope_activations_scope ON scope_activations (scope_id, ts);
     CREATE INDEX scope_activations_message ON scope_activations (message_id);",
    ),
    M::up("ALTER TABLE deliveries DROP COLUMN kind;"),
];

/// [`SCHEMA`] as the connection applies it.
const MIGRATIONS: Migrations<'static> = Migrations::from_slice(SCHEMA);

/// The `user_version` a database at the current shape carries.
pub const SCHEMA_VERSION: usize = SCHEMA.len();

/// The table every other one hangs off, whose presence says a database already
/// carries the schema.
const ROOT_TABLE: &str = "hook_events";

/// The version whose shape a database carrying [`ROOT_TABLE`] and no
/// `user_version` has: the bootstrap that recorded no version created the
/// tables of version 1 and nothing after them.
const BOOTSTRAPPED_VERSION: i64 = 1;

/// Open the database and bring its schema to [`SCHEMA_VERSION`].
fn open_connection(path: &Path) -> Result<Connection, StatsError> {
    let to_error = |source: rusqlite::Error| StatsError::Sqlite {
        path: path.to_path_buf(),
        source,
    };
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| StatsError::Sqlite {
            path: path.to_path_buf(),
            source: rusqlite::Error::ToSqlConversionFailure(Box::new(error)),
        })?;
    }
    let mut connection = Connection::open(path).map_err(to_error)?;
    // Write-ahead logging so that a reader (the stats API, a test) never blocks
    // the writer and sees every committed row. Outside the migrations, which
    // run in a transaction, where `journal_mode` has no effect.
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(to_error)?;
    stamp_existing_schema(&connection).map_err(to_error)?;
    MIGRATIONS
        .to_latest(&mut connection)
        .map_err(|source| StatsError::Migration {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(connection)
}

/// Record the version of a database that carries the schema but no
/// `user_version`.
///
/// sqlite reports `user_version` 0 both for a database with nothing in it and
/// for one created before the version was recorded, and the two need opposite
/// treatment: the empty one is built by the migrations, the other is already at
/// the shape of [`BOOTSTRAPPED_VERSION`] and would be built over. [`ROOT_TABLE`] in
/// `sqlite_master` is what tells them apart.
fn stamp_existing_schema(connection: &Connection) -> Result<(), rusqlite::Error> {
    let version: i64 =
        connection.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?;
    if version != 0 {
        return Ok(());
    }
    let carried: i64 = connection.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![ROOT_TABLE],
        |row| row.get(0),
    )?;
    if carried == 0 {
        return Ok(());
    }
    connection.pragma_update(None, "user_version", BOOTSTRAPPED_VERSION)
}

/// Insert records in the order they were queued, each group in one transaction
/// so that an event and its trigger fires and deliveries are never half written.
fn write_records(mut connection: Connection, mut receiver: mpsc::Receiver<Record>) {
    while let Some(record) = receiver.blocking_recv() {
        match record {
            Record::Hook(record) => {
                if let Err(error) = insert_hook_event(&mut connection, &record) {
                    tracing::warn!("statistics write failed: {error}");
                }
            }
            Record::ToolCall(record) => {
                if let Err(error) = insert_tool_call(&connection, &record) {
                    tracing::warn!("statistics write failed: {error}");
                }
            }
            Record::Activations(record) => {
                if let Err(error) = insert_activations(&mut connection, &record) {
                    tracing::warn!("activation log write failed: {error}");
                }
            }
            Record::PruneActivations(cutoff) => {
                if let Err(error) = activations::prune(&mut connection, cutoff) {
                    tracing::warn!("pruning the activation log failed: {error}");
                }
            }
            Record::Flush(answer) => {
                let _ = answer.send(());
            }
        }
    }
}

fn insert_hook_event(
    connection: &mut Connection,
    record: &HookEventRecord,
) -> Result<(), rusqlite::Error> {
    let transaction = connection.transaction()?;
    let ts = record.ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    transaction.execute(
        "INSERT INTO hook_events
             (ts, machine, session_id, agent, event, context_tokens, answer_chars,
              latency_us, decision)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            ts,
            record.machine,
            record.session_id,
            record.agent,
            record.event,
            record.context_tokens.map(|tokens| tokens as i64),
            record.answer_chars as i64,
            record.latency_us as i64,
            record.decision.as_str(),
        ],
    )?;
    let event_id = transaction.last_insert_rowid();
    for fire in &record.triggers {
        transaction.execute(
            "INSERT INTO trigger_fires (event_id, scope_id, field, pattern, activated_new)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                event_id,
                fire.scope_id,
                fire.field,
                fire.pattern,
                i64::from(fire.activated_new)
            ],
        )?;
    }
    for forgotten in &record.forgotten {
        transaction.execute(
            "INSERT INTO scope_forgettings
                 (event_id, scope_id, tokens_since_trigger, tokens_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                event_id,
                forgotten.scope_id,
                forgotten.tokens_since_trigger as i64,
                forgotten.tokens_at as i64
            ],
        )?;
    }
    for delivery in &record.deliveries {
        transaction.execute(
            "INSERT INTO deliveries (event_id, memory, form, reason, bytes, scope, chars)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                event_id,
                delivery.memory,
                delivery.form,
                delivery.reason,
                delivery.bytes as i64,
                delivery.scope,
                delivery.chars as i64
            ],
        )?;
    }
    let key = ContextKey::subagent(&record.machine, &record.session_id, &record.agent);
    activations::insert(&transaction, &ts, &key, &record.activations)?;
    transaction.commit()
}

fn insert_activations(
    connection: &mut Connection,
    record: &ActivationRecord,
) -> Result<(), rusqlite::Error> {
    let transaction = connection.transaction()?;
    let ts = record.ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    activations::insert(&transaction, &ts, &record.key, &record.activations)?;
    transaction.commit()
}

fn insert_tool_call(
    connection: &Connection,
    record: &ToolCallRecord,
) -> Result<(), rusqlite::Error> {
    connection
        .execute(
            "INSERT INTO tool_calls (ts, tool, session_key, memory, scope, ok)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                record.ts.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                record.tool,
                record.session_key,
                record.memory,
                record.scope,
                i64::from(record.ok)
            ],
        )
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{Clock, FixedClock};

    /// One hook event with the deliveries given, written into `connection`.
    fn record(
        connection: &mut Connection,
        key: &ContextKey,
        event: &str,
        deliveries: Vec<(&str, &str)>,
    ) {
        insert_hook_event(
            connection,
            &HookEventRecord {
                ts: Utc::now(),
                machine: key.machine.clone(),
                session_id: key.session_id.clone(),
                agent: key.agent.clone(),
                event: event.to_string(),
                context_tokens: Some(10_000),
                answer_chars: 100 * deliveries.len() as u64,
                latency_us: 1,
                decision: Decision::Context,
                triggers: Vec::new(),
                forgotten: Vec::new(),
                deliveries: deliveries
                    .into_iter()
                    .map(|(memory, reason)| Delivery {
                        memory: memory.to_string(),
                        form: "full".to_string(),
                        reason: reason.to_string(),
                        scope: "global".to_string(),
                        chars: 100,
                        bytes: 100,
                    })
                    .collect(),
                activations: Activations::default(),
            },
        )
        .expect("the event is written");
    }

    /// One hook event at `ts` with the deliveries given as memory, section and
    /// length, written into `connection`.
    fn record_at(
        connection: &mut Connection,
        ts: DateTime<Utc>,
        key: &ContextKey,
        deliveries: Vec<(&str, &str, u64)>,
    ) {
        insert_hook_event(
            connection,
            &HookEventRecord {
                ts,
                machine: key.machine.clone(),
                session_id: key.session_id.clone(),
                agent: key.agent.clone(),
                event: "UserPromptSubmit".to_string(),
                context_tokens: Some(10_000),
                answer_chars: deliveries.iter().map(|(_, _, chars)| chars).sum(),
                latency_us: 1,
                decision: Decision::Context,
                triggers: Vec::new(),
                forgotten: Vec::new(),
                deliveries: deliveries
                    .into_iter()
                    .map(|(memory, scope, chars)| Delivery {
                        memory: memory.to_string(),
                        form: "full".to_string(),
                        reason: "new".to_string(),
                        scope: scope.to_string(),
                        chars,
                        bytes: chars,
                    })
                    .collect(),
                activations: Activations::default(),
            },
        )
        .expect("the event is written");
    }

    /// An instant this many seconds after the fixture's first event.
    fn at(seconds: i64) -> DateTime<Utc> {
        FixedClock::at_epoch_day().now() + chrono::Duration::seconds(seconds)
    }

    /// Detects a scope charged for text printed under another scope, and a
    /// memory whose cost is summed from the catalog rather than from the rows:
    /// the whole point of the section accounting is that a scope's cost is the
    /// text its own sections carried.
    ///
    /// Expectation source: the rows written here. `bench-power` is printed under
    /// `global` twice, 100 and 120 characters, and under `workshop` once, 90; so
    /// `global` cost 220 over two events and the memory cost 310.
    #[test]
    fn a_scopes_cost_is_the_length_of_the_sections_printed_under_it() {
        let directory = tempfile::TempDir::new().expect("a temporary directory");
        let path = directory.path().join("stats.sqlite3");
        let mut connection = open_connection(&path).expect("the database opens");
        let key = ContextKey::main("alpha", "session-1");
        record_at(
            &mut connection,
            at(0),
            &key,
            vec![("bench-power", "global", 100)],
        );
        record_at(
            &mut connection,
            at(60),
            &key,
            vec![
                ("bench-power", "global", 120),
                ("widget-naming", "widgets", 70),
            ],
        );
        record_at(
            &mut connection,
            at(120),
            &key,
            vec![("bench-power", "workshop", 90)],
        );
        drop(connection);
        let reader = StatsReader::open(&path).expect("the database is readable");

        let scopes = reader
            .scope_stats(&Filter::all(), &[], &BTreeSet::new())
            .expect("the scopes are readable");
        assert_eq!(
            scopes
                .iter()
                .map(|row| (row.scope_id.as_str(), row.chars, row.deliveries))
                .collect::<Vec<_>>(),
            vec![("global", 220, 2), ("widgets", 70, 1), ("workshop", 90, 1)],
            "each scope must be charged its own sections and the events that printed them"
        );

        let memories = reader
            .memory_stats(&Filter::all())
            .expect("the memories are readable");
        let bench = memories
            .iter()
            .find(|row| row.memory == "bench-power")
            .expect("the memory was delivered");
        assert_eq!(
            bench.chars, 310,
            "a memory costs the sum of its rows, got {bench:?}"
        );
    }

    /// Detects a window that reads the whole log, or one that excludes the
    /// events at its own edges: every figure of the statistics page is read over
    /// a window, so a window that is not honoured reports the wrong period.
    ///
    /// Expectation source: the three events above, one minute apart, against a
    /// window from the second to the third.
    #[test]
    fn a_window_reads_the_events_inside_it_and_the_ones_at_its_edges() {
        let directory = tempfile::TempDir::new().expect("a temporary directory");
        let path = directory.path().join("stats.sqlite3");
        let mut connection = open_connection(&path).expect("the database opens");
        let key = ContextKey::main("alpha", "session-1");
        record_at(
            &mut connection,
            at(0),
            &key,
            vec![("bench-power", "global", 100)],
        );
        record_at(
            &mut connection,
            at(60),
            &key,
            vec![("bench-power", "global", 120)],
        );
        record_at(
            &mut connection,
            at(120),
            &key,
            vec![("bench-power", "global", 90)],
        );
        drop(connection);
        let reader = StatsReader::open(&path).expect("the database is readable");

        let inside = reader
            .memory_stats(&Filter::over(Window::between(at(60), at(120))))
            .expect("the memories are readable");
        assert_eq!(
            inside.first().map(|row| (row.chars, row.shown_full_new)),
            Some((210, 2)),
            "the window must hold the events at both its edges and nothing before it, got \
             {inside:?}"
        );

        let before = reader
            .memory_stats(&Filter::over(Window::between(at(-120), at(-60))))
            .expect("the memories are readable");
        assert!(
            before.is_empty(),
            "a window before every event must read nothing, got {before:?}"
        );
    }

    /// Detects a delivery log that answers for the wrong memory, loses a
    /// repeat, or reports the events in an order that is not the order they
    /// were written: the log is read to see what one memory cost one context
    /// over a session, and each of those makes it say something else.
    ///
    /// Expectation source: the rows written here, which are the only ones in
    /// the database.
    #[test]
    fn the_delivery_log_of_one_memory_is_its_own_events_in_the_order_they_happened() {
        let directory = tempfile::TempDir::new().expect("a temporary directory");
        let path = directory.path().join("stats.sqlite3");
        let mut connection = open_connection(&path).expect("the database opens");
        let key = ContextKey::subagent("alpha", "session-1", "agent-7");
        record(
            &mut connection,
            &key,
            "SubagentStart",
            vec![("bench-power", "new"), ("widget-naming", "new")],
        );
        record(
            &mut connection,
            &key,
            "PreToolUse",
            vec![("bench-power", "stale")],
        );
        drop(connection);

        let rows = StatsReader::open(&path)
            .expect("the database is readable")
            .deliveries_of("bench-power")
            .expect("the log is readable");

        assert_eq!(
            rows.iter()
                .map(|row| (row.event.as_str(), row.reason.as_str()))
                .collect::<Vec<_>>(),
            vec![("SubagentStart", "new"), ("PreToolUse", "stale")],
            "the log must carry every event of this memory, oldest first, got {rows:?}"
        );
        assert_eq!(
            rows[0].session_key,
            key.to_string(),
            "a delivery names the context it was made into, got {:?}",
            rows[0]
        );
    }

    /// Detects a percentile off by one rank, which is invisible in a report but
    /// turns a latency budget into the wrong answer: with a hundred
    /// measurements of 1 to 100 µs, nearest rank puts p50 at 50 and p99 at 99.
    ///
    /// Expectation source: the nearest-rank definition, the value at rank
    /// `ceil(p * n / 100)` of the sorted measurements, counting from one.
    #[test]
    fn nearest_rank_percentiles_are_the_ranked_measurements() {
        let measurements: Vec<u64> = (1..=100).collect();
        assert_eq!(nearest_rank(&measurements, 50), 50);
        assert_eq!(nearest_rank(&measurements, 90), 90);
        assert_eq!(nearest_rank(&measurements, 99), 99);
    }

    /// Detects percentiles that read past the end of a short series, or report
    /// the same rank for every percentile: two measurements have a p50 of the
    /// lower and a p99 of the higher, and one measurement is every percentile.
    #[test]
    fn a_series_too_short_for_a_percentile_reports_a_measurement_it_has() {
        assert_eq!(nearest_rank(&[10, 20], 50), 10);
        assert_eq!(nearest_rank(&[10, 20], 99), 20);
        assert_eq!(nearest_rank(&[7], 99), 7);
        assert_eq!(
            nearest_rank(&[], 50),
            0,
            "nothing measured has no percentile"
        );
    }

    /// Detects a count printed in the wrong unit, divided by 1000 instead of
    /// 1024, or shown without its one decimal.
    ///
    /// Expectation source: the unit table decided in issue #12, which the
    /// frontend's `formatBytes` is pinned to as well.
    #[test]
    fn a_byte_count_is_shown_in_the_unit_that_fits_it() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(25_205), "24.6 KB");
        assert_eq!(format_bytes(1_258_291), "1.2 MB");
        assert_eq!(format_bytes(2_684_354_560), "2.5 GB");
    }

    /// Detects a count whose decimal rounds up to 1024.0 of a unit keeping that
    /// unit, which is not the unit that fits it.
    #[test]
    fn a_count_that_rounds_up_to_a_full_unit_moves_up_a_unit() {
        assert_eq!(format_bytes(1_048_530), "1.0 MB");
        assert_eq!(format_bytes(1_073_689_396), "1.0 GB");
    }

    /// Detects a newest timestamp chosen by string order across a boundary
    /// where string order and time order differ: the later instant wins, and a
    /// timestamp that cannot be read never beats one that can.
    #[test]
    fn the_newest_delivery_timestamp_is_the_latest_instant() {
        let mut newest = None;
        keep_newest(&mut newest, "2026-01-02T03:04:05+00:00".to_string());
        keep_newest(&mut newest, "2026-01-02T02:04:05-02:00".to_string());
        assert_eq!(
            instant_of(newest.as_deref().expect("a timestamp was kept")),
            instant_of("2026-01-02T04:04:05+00:00"),
            "the later instant must win however it is spelled"
        );
        keep_newest(&mut newest, "not a timestamp".to_string());
        assert_eq!(
            instant_of(newest.as_deref().expect("a timestamp was kept")),
            instant_of("2026-01-02T04:04:05+00:00"),
            "an unreadable timestamp must not be reported as the newest"
        );
    }
}
