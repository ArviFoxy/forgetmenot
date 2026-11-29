//! Reading the log over a span of time: what was delivered, when, and to whom.
//!
//! Every query here reads `hook_events` and the rows that hang off it, narrowed
//! by a [`Filter`]: a span of time, one session, one scope. A delivery's cost is
//! the `chars` its row recorded, which is the length of the text the renderer
//! printed for it; nothing is derived from the catalog or from a set of scopes.
//!
//! Characters become tokens in exactly one place, [`tokens_of`], so the number a
//! page shows and the number the command prints come from the same arithmetic.

use chrono::{DateTime, Duration, Utc};
use rusqlite::types::Value as SqlValue;
use rusqlite::{ToSql, params_from_iter};
use serde::Serialize;

use super::activations::{Order, PAGE_LIMIT_DEFAULT, PAGE_LIMIT_MAX};
use super::{StatsError, StatsReader};
use crate::context::{ContextKey, MAIN_AGENT};

/// Tokens for a length of delivered text: `chars / characters_per_token`,
/// rounded up.
///
/// The only conversion in the server. A divisor that is not a positive number
/// would make every figure infinite or negative, so it is read as one character
/// per token, which is the most a text can cost.
pub fn tokens_of(chars: u64, characters_per_token: f64) -> u64 {
    if !characters_per_token.is_finite() || characters_per_token <= 0.0 {
        return chars;
    }
    (chars as f64 / characters_per_token).ceil() as u64
}

/// The span of time a query covers. An absent bound is open at that end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

impl Window {
    /// The window from `from` to `to`, both ends included.
    pub fn between(from: DateTime<Utc>, to: DateTime<Utc>) -> Self {
        Self {
            from: Some(from),
            to: Some(to),
        }
    }

    /// The window that reaches `length` back from `now`.
    pub fn last(length: Duration, now: DateTime<Utc>) -> Self {
        Self::between(now - length, now)
    }
}

/// Which rows a query reads: a span of time, one session, one scope, and
/// whether a session's subagents are read with it.
///
/// The default reads the whole log with the subagents counted, which is what a
/// request that names no filter asks for.
#[derive(Clone, Debug)]
pub struct Filter {
    pub window: Window,
    /// One session, by the key the MCP tools take. The agent part of the key
    /// names which context of the session sent it and is not matched:
    /// `include_subagents` is what decides how much of the session is read.
    pub session: Option<ContextKey>,
    /// One scope, matched against the section a memory was printed under.
    pub scope: Option<String>,
    /// Whether the rows of a session's subagents are read with the session's
    /// own.
    ///
    /// Every context Claude Code opens inside a session carries that session's
    /// id, whatever depth it sits at, so reading a whole session and its
    /// descendants is ignoring the `agent` column and reading the session
    /// alone is requiring [`MAIN_AGENT`] in it.
    pub include_subagents: bool,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            window: Window::default(),
            session: None,
            scope: None,
            include_subagents: true,
        }
    }
}

impl Filter {
    /// The filter that reads the whole log.
    pub fn all() -> Self {
        Self::default()
    }

    /// The same filter over one window.
    pub fn over(window: Window) -> Self {
        Self {
            window,
            ..Self::default()
        }
    }

    /// The `WHERE` clause and its values for a query over `hook_events`, with
    /// the scope filter applied to the delivery rows when `deliveries` says the
    /// query joins them.
    ///
    /// A query that does not read delivery rows cannot honour a scope filter,
    /// so it is given none: `deliveries` is what says which of the two a query
    /// is.
    pub(crate) fn clause(&self, deliveries: bool) -> (String, Vec<SqlValue>) {
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        self.push_window(&mut conditions, &mut values, "hook_events.ts");
        self.push_session(&mut conditions, &mut values);
        if deliveries && let Some(scope) = &self.scope {
            conditions.push("deliveries.scope = ?".to_string());
            values.push(SqlValue::Text(scope.clone()));
        }
        (where_of(&conditions), values)
    }

    /// The same for a query over `tool_calls`, which names its context by the
    /// printed session key rather than by the three columns and knows no scope.
    ///
    /// A key is `machine/session-id` for a main context and carries the agent
    /// id as a third part for a subagent, so the descendants of a session are
    /// the keys that begin with the session's own key and a slash, and a main
    /// context is a key with no third part.
    pub(crate) fn tool_call_clause(&self) -> (String, Vec<SqlValue>) {
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        self.push_window(&mut conditions, &mut values, "tool_calls.ts");
        match (&self.session, self.include_subagents) {
            (Some(session), true) => {
                let session = session.session_context().to_string();
                let descendants = format!("{session}/");
                conditions.push(
                    "(tool_calls.session_key = ?
                      OR substr(tool_calls.session_key, 1, ?) = ?)"
                        .to_string(),
                );
                values.push(SqlValue::Text(session));
                values.push(SqlValue::Integer(descendants.chars().count() as i64));
                values.push(SqlValue::Text(descendants));
            }
            (Some(session), false) => {
                conditions.push("tool_calls.session_key = ?".to_string());
                values.push(SqlValue::Text(session.session_context().to_string()));
            }
            (None, true) => {}
            (None, false) => conditions.push("tool_calls.session_key NOT LIKE '%/%/%'".to_string()),
        }
        (where_of(&conditions), values)
    }

    fn push_window(&self, conditions: &mut Vec<String>, values: &mut Vec<SqlValue>, column: &str) {
        if let Some(from) = self.window.from {
            conditions.push(format!("{column} >= ?"));
            values.push(SqlValue::Text(stamp(from)));
        }
        if let Some(to) = self.window.to {
            conditions.push(format!("{column} <= ?"));
            values.push(SqlValue::Text(stamp(to)));
        }
    }

    fn push_session(&self, conditions: &mut Vec<String>, values: &mut Vec<SqlValue>) {
        if let Some(session) = &self.session {
            conditions.push("hook_events.machine = ? AND hook_events.session_id = ?".to_string());
            values.push(SqlValue::Text(session.machine.clone()));
            values.push(SqlValue::Text(session.session_id.clone()));
        }
        if !self.include_subagents {
            conditions.push("hook_events.agent = ?".to_string());
            values.push(SqlValue::Text(MAIN_AGENT.to_string()));
        }
    }
}

/// A timestamp in the form the log writes, so that a bound compares against a
/// recorded timestamp as text.
///
/// The log records whole seconds, so a bound is compared at that resolution: a
/// sub-second part is dropped rather than rounded, at both ends.
pub(super) fn stamp(instant: DateTime<Utc>) -> String {
    instant.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The conditions as a `WHERE` clause, empty when there are none.
fn where_of(conditions: &[String]) -> String {
    match conditions.is_empty() {
        true => String::new(),
        false => format!(" WHERE {}", conditions.join(" AND ")),
    }
}

/// The values of a clause as query parameters.
pub(crate) fn parameters(values: &[SqlValue]) -> Vec<&dyn ToSql> {
    values.iter().map(|value| value as &dyn ToSql).collect()
}

/// How long the windows of the summary reach back, with the name each is
/// reported under.
pub const SUMMARY_WINDOWS: [(&str, i64); 4] =
    [("5m", 300), ("1h", 3_600), ("1d", 86_400), ("7d", 604_800)];

/// What happened in one window of the summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SummaryRow {
    /// The window's name, one of [`SUMMARY_WINDOWS`].
    pub name: String,
    /// Characters of delivered text, which [`tokens_of`] turns into tokens.
    pub chars: u64,
    pub events: u64,
    /// Tool calls the server stopped so a pinned memory could be read first.
    pub held: u64,
    /// Scopes that turned themselves off because their `forget` rule was
    /// reached.
    pub forgettings: u64,
}

/// One bucket of the delivered-tokens series.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SeriesPoint {
    /// The bucket's start, as RFC 3339 in UTC.
    pub t: String,
    /// Characters of delivered text in this bucket.
    pub chars: u64,
    /// Deliveries that put text in an answer; a withdrawal and a memory that
    /// only shrank are rows of the log but carry no text, so neither is one.
    pub deliveries: u64,
}

/// One hook event of one context, as the per-session chart reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionEventRow {
    /// When the event was answered, as the log wrote it.
    pub t: String,
    pub event: String,
    /// The context size Claude Code reported at this event, absent when the
    /// event carried none. Claude Code's own measurement, never fitted to the
    /// figure beside it.
    pub context_tokens: Option<u64>,
    /// Characters the answer to this event carried, which [`tokens_of`] turns
    /// into tokens.
    pub answer_chars: u64,
}

/// How long a bucket of the series is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bucket {
    Minute,
    Hour,
    Day,
}

/// The fewest points a bucket may give and still be read as a series rather
/// than as a handful of bars.
const FEWEST_POINTS: i64 = 20;

/// The most points a bucket may give: past this a line is denser than a chart
/// can show and the answer is larger than the page needs.
const MOST_POINTS: i64 = 200;

impl Bucket {
    /// The bucket of this name, or `None` when the name is not one of them.
    /// `auto` is not a bucket; it is a request for [`Bucket::automatic`].
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "minute" => Some(Bucket::Minute),
            "hour" => Some(Bucket::Hour),
            "day" => Some(Bucket::Day),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Bucket::Minute => "minute",
            Bucket::Hour => "hour",
            Bucket::Day => "day",
        }
    }

    pub fn seconds(self) -> i64 {
        match self {
            Bucket::Minute => 60,
            Bucket::Hour => 3_600,
            Bucket::Day => 86_400,
        }
    }

    /// The next bucket up, `None` for the coarsest.
    fn coarser(self) -> Option<Self> {
        match self {
            Bucket::Minute => Some(Bucket::Hour),
            Bucket::Hour => Some(Bucket::Day),
            Bucket::Day => None,
        }
    }

    /// The bucket for a window of `span`: the coarsest that gives at least
    /// [`FEWEST_POINTS`] points, stepped up again while it would give more than
    /// [`MOST_POINTS`].
    ///
    /// A window too short for any bucket to reach the floor is bucketed by the
    /// minute, which is the finest there is, and a window so long that even days
    /// pass the ceiling is bucketed by the day, because nothing is coarser.
    pub fn automatic(span: Duration) -> Self {
        let seconds = span.num_seconds().max(0);
        let mut chosen = Bucket::Minute;
        for bucket in [Bucket::Day, Bucket::Hour, Bucket::Minute] {
            if seconds / bucket.seconds() >= FEWEST_POINTS {
                chosen = bucket;
                break;
            }
        }
        while seconds / chosen.seconds() > MOST_POINTS {
            match chosen.coarser() {
                Some(coarser) => chosen = coarser,
                None => break,
            }
        }
        chosen
    }

    /// The SQL that names a row's bucket by its start, as RFC 3339 in UTC.
    ///
    /// Timestamps are written as RFC 3339 in UTC, so the leading characters of
    /// one are the day, the hour and the minute it falls in.
    fn start_expression(self) -> &'static str {
        match self {
            Bucket::Minute => "substr(hook_events.ts, 1, 16) || ':00Z'",
            Bucket::Hour => "substr(hook_events.ts, 1, 13) || ':00:00Z'",
            Bucket::Day => "substr(hook_events.ts, 1, 10) || 'T00:00:00Z'",
        }
    }
}

impl StatsReader {
    /// What was delivered, answered, held and forgotten in each of the
    /// [`SUMMARY_WINDOWS`], counted back from `now`.
    ///
    /// Each window replaces `filter`'s own, so the rest of the filter narrows
    /// every window alike: the subagents are counted in all four or in none.
    pub fn summary(
        &self,
        filter: &Filter,
        now: DateTime<Utc>,
    ) -> Result<Vec<SummaryRow>, StatsError> {
        let mut rows = Vec::new();
        for (name, seconds) in SUMMARY_WINDOWS {
            let filter = Filter {
                window: Window::last(Duration::seconds(seconds), now),
                ..filter.clone()
            };
            let (events_where, events_values) = filter.clause(false);
            let (delivery_where, delivery_values) = filter.clause(true);
            let chars = self.value(
                &format!(
                    "SELECT coalesce(sum(deliveries.chars), 0) FROM deliveries
                     JOIN hook_events ON hook_events.id = deliveries.event_id{delivery_where}"
                ),
                &parameters(&delivery_values),
            )?;
            let events = self.value(
                &format!("SELECT count(*) FROM hook_events{events_where}"),
                &parameters(&events_values),
            )?;
            let held = self.value(
                &format!(
                    "SELECT sum(CASE WHEN hook_events.decision = 'deny' THEN 1 ELSE 0 END)
                     FROM hook_events{events_where}"
                ),
                &parameters(&events_values),
            )?;
            let forgettings = self.value(
                &format!(
                    "SELECT count(*) FROM scope_forgettings
                     JOIN hook_events ON hook_events.id = scope_forgettings.event_id{events_where}"
                ),
                &parameters(&events_values),
            )?;
            rows.push(SummaryRow {
                name: name.to_string(),
                chars,
                events,
                held,
                forgettings,
            });
        }
        Ok(rows)
    }

    /// Delivered characters and deliveries per bucket, oldest first.
    ///
    /// A bucket nothing was delivered in is left out: the series is what was
    /// sent, and a page draws the gaps.
    pub fn series(&self, filter: &Filter, bucket: Bucket) -> Result<Vec<SeriesPoint>, StatsError> {
        let (clause, values) = filter.clause(true);
        let start = bucket.start_expression();
        self.rows(
            &format!(
                "SELECT {start} AS bucket_start,
                        coalesce(sum(deliveries.chars), 0),
                        sum(CASE WHEN deliveries.chars > 0 THEN 1 ELSE 0 END)
                 FROM deliveries JOIN hook_events ON hook_events.id = deliveries.event_id{clause}
                 GROUP BY bucket_start
                 ORDER BY bucket_start"
            ),
            &parameters(&values),
            |row| {
                Ok(SeriesPoint {
                    t: row.get(0)?,
                    chars: row.get::<_, i64>(1)?.max(0) as u64,
                    deliveries: row.get::<_, i64>(2)?.max(0) as u64,
                })
            },
        )
    }

    /// The span the events this filter selects cover, `None` when it selects
    /// none.
    ///
    /// What `auto` chooses its bucket from when the request names no window: the
    /// series covers the log, so the bucket has to fit the log.
    pub fn span(&self, filter: &Filter) -> Result<Option<(String, String)>, StatsError> {
        let (clause, values) = filter.clause(false);
        let bounds = self.rows(
            &format!("SELECT min(hook_events.ts), max(hook_events.ts) FROM hook_events{clause}"),
            &parameters(&values),
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            },
        )?;
        Ok(match bounds.into_iter().next() {
            Some((Some(first), Some(last))) => Some((first, last)),
            _ => None,
        })
    }

    /// Every hook event of one context, oldest first, with the context size it
    /// reported and the characters its answer carried.
    ///
    /// The context is the one `key` names and no other: a subagent's chart is
    /// the subagent's own events, so all three columns of the key are matched
    /// here, where a [`Filter`]'s session matches a whole session.
    ///
    /// Empty for a context the log has never seen, which is how a caller tells
    /// an unknown key from a quiet one.
    pub fn session_series(
        &self,
        key: &ContextKey,
        window: Window,
    ) -> Result<Vec<SessionEventRow>, StatsError> {
        let (clause, mut values) = Filter::over(window).clause(false);
        let joiner = match clause.is_empty() {
            true => " WHERE ",
            false => " AND ",
        };
        let clause = format!(
            "{clause}{joiner}hook_events.machine = ? AND hook_events.session_id = ? \
             AND hook_events.agent = ?"
        );
        values.push(SqlValue::Text(key.machine.clone()));
        values.push(SqlValue::Text(key.session_id.clone()));
        values.push(SqlValue::Text(key.agent.clone()));
        self.rows(
            &format!(
                "SELECT hook_events.ts, hook_events.event, hook_events.context_tokens,
                        coalesce(hook_events.answer_chars, 0)
                 FROM hook_events{clause}
                 ORDER BY hook_events.id"
            ),
            &parameters(&values),
            |row| {
                Ok(SessionEventRow {
                    t: row.get(0)?,
                    event: row.get(1)?,
                    context_tokens: row
                        .get::<_, Option<i64>>(2)?
                        .map(|tokens| tokens.max(0) as u64),
                    answer_chars: row.get::<_, i64>(3)?.max(0) as u64,
                })
            },
        )
    }

    /// One number out of `query`, zero when the query has no rows to read.
    fn value(&self, query: &str, parameters: &[&dyn ToSql]) -> Result<u64, StatsError> {
        let counted = self.rows(query, parameters, |row| row.get::<_, Option<i64>>(0))?;
        Ok(counted.into_iter().next().flatten().unwrap_or(0).max(0) as u64)
    }

    /// Every row of `query`, read with `read`, with the parameters bound in
    /// order.
    pub(super) fn rows<T>(
        &self,
        query: &str,
        parameters: &[&dyn ToSql],
        read: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
    ) -> Result<Vec<T>, StatsError> {
        let mut statement = self
            .connection()
            .prepare(query)
            .map_err(|source| self.failed(source))?;
        let mapped = statement
            .query_map(params_from_iter(parameters.iter()), |row| read(row))
            .map_err(|source| self.failed(source))?;
        let mut collected = Vec::new();
        for row in mapped {
            collected.push(row.map_err(|source| self.failed(source))?);
        }
        Ok(collected)
    }
}

/// Parameters for reading one keyset-paginated slice of a raw statistics log
/// table.
#[derive(Clone, Debug)]
pub struct LogQuery {
    pub filter: Filter,
    /// Optional memory id filter (honoured by `deliveries` and `tool_calls`).
    pub memory: Option<String>,
    pub order: Order,
    /// Rows per page, clamped to `1..=PAGE_LIMIT_MAX` on paginated queries.
    pub limit: usize,
    /// Only rows with an id strictly below this cursor (used with `Newest`).
    pub before: Option<i64>,
    /// Only rows with an id strictly above this cursor (used with `Oldest`).
    pub after: Option<i64>,
}

impl Default for LogQuery {
    fn default() -> Self {
        Self {
            filter: Filter::default(),
            memory: None,
            order: Order::default(),
            limit: PAGE_LIMIT_DEFAULT,
            before: None,
            after: None,
        }
    }
}

/// One keyset-paginated page of raw log rows.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LogPage<T> {
    pub entries: Vec<T>,
    /// Cursor for the next page when more rows follow (`before` when reading
    /// newest first, `after` when reading oldest first).
    pub next: Option<i64>,
}

/// One row of the `hook_events` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HookEventLogRow {
    pub id: i64,
    pub ts: String,
    pub session_key: String,
    pub event: String,
    pub context_tokens: Option<u64>,
    pub latency_us: u64,
    pub decision: String,
    pub answer_chars: u64,
}

/// One row of the `trigger_fires` table, enriched with its parent event fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TriggerFireLogRow {
    pub id: i64,
    pub event_id: i64,
    pub ts: String,
    pub session_key: String,
    pub event: String,
    pub decision: String,
    pub scope_id: String,
    pub field: String,
    pub pattern: String,
    pub activated_new: bool,
}

/// One row of the `deliveries` table, enriched with its parent event fields.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DeliveryLogRow {
    pub id: i64,
    pub event_id: i64,
    pub ts: String,
    pub session_key: String,
    pub event: String,
    pub memory: String,
    pub form: String,
    pub reason: String,
    pub scope: Option<String>,
    pub chars: u64,
    pub bytes: u64,
}

/// One row of the `tool_calls` table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolCallLogRow {
    pub id: i64,
    pub ts: String,
    pub tool: String,
    pub session_key: String,
    pub memory: Option<String>,
    pub scope: Option<String>,
    pub ok: bool,
}

/// Format a hook-event row's `(machine, session_id, agent)` triple as the
/// canonical context key.
fn row_context_key(row: &rusqlite::Row<'_>, machine_col: usize) -> rusqlite::Result<String> {
    Ok(ContextKey::subagent(
        row.get::<_, String>(machine_col)?,
        row.get::<_, String>(machine_col + 1)?,
        row.get::<_, String>(machine_col + 2)?,
    )
    .to_string())
}

/// Append window, context/subagent, and keyset cursor conditions for a query
/// over `hook_events` (or a table joined to it).
fn push_hook_log_conditions(
    query: &LogQuery,
    id_column: &str,
    conditions: &mut Vec<String>,
    values: &mut Vec<SqlValue>,
) {
    query
        .filter
        .push_window(conditions, values, "hook_events.ts");
    if let Some(session) = &query.filter.session {
        conditions.push("hook_events.machine = ? AND hook_events.session_id = ?".to_string());
        values.push(SqlValue::Text(session.machine.clone()));
        values.push(SqlValue::Text(session.session_id.clone()));
        if session.is_subagent() || !query.filter.include_subagents {
            conditions.push("hook_events.agent = ?".to_string());
            values.push(SqlValue::Text(session.agent.clone()));
        }
    } else if !query.filter.include_subagents {
        conditions.push("hook_events.agent = ?".to_string());
        values.push(SqlValue::Text(MAIN_AGENT.to_string()));
    }
    push_cursor_conditions(query, id_column, conditions, values);
}

fn push_cursor_conditions(
    query: &LogQuery,
    id_column: &str,
    conditions: &mut Vec<String>,
    values: &mut Vec<SqlValue>,
) {
    if let Some(before) = query.before {
        conditions.push(format!("{id_column} < ?"));
        values.push(SqlValue::Integer(before));
    }
    if let Some(after) = query.after {
        conditions.push(format!("{id_column} > ?"));
        values.push(SqlValue::Integer(after));
    }
}

fn order_direction(order: Order) -> &'static str {
    match order {
        Order::Oldest => "ASC",
        Order::Newest => "DESC",
    }
}

fn finish_page<T>(mut entries: Vec<T>, limit: usize, id_of: impl Fn(&T) -> i64) -> LogPage<T> {
    let next = if entries.len() > limit {
        entries.truncate(limit);
        entries.last().map(id_of)
    } else {
        None
    };
    LogPage { entries, next }
}

impl StatsReader {
    /// One keyset-paginated page of `hook_events`.
    pub fn hook_events_log(
        &self,
        query: &LogQuery,
    ) -> Result<LogPage<HookEventLogRow>, StatsError> {
        self.hook_events_log_capped(query, PAGE_LIMIT_MAX)
    }

    /// One oldest-first batch of `hook_events` for streaming export.
    pub fn hook_events_batch(
        &self,
        filter: &Filter,
        after_id: Option<i64>,
        batch_size: usize,
    ) -> Result<Vec<HookEventLogRow>, StatsError> {
        let cap = batch_size.max(1);
        let query = LogQuery {
            filter: filter.clone(),
            memory: None,
            order: Order::Oldest,
            limit: cap,
            before: None,
            after: after_id,
        };
        Ok(self.hook_events_log_capped(&query, cap)?.entries)
    }

    fn hook_events_log_capped(
        &self,
        query: &LogQuery,
        max_limit: usize,
    ) -> Result<LogPage<HookEventLogRow>, StatsError> {
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        push_hook_log_conditions(query, "hook_events.id", &mut conditions, &mut values);
        let clause = where_of(&conditions);
        let direction = order_direction(query.order);
        let limit = query.limit.clamp(1, max_limit);
        values.push(SqlValue::Integer(limit as i64 + 1));
        let entries = self.rows(
            &format!(
                "SELECT hook_events.id, hook_events.ts,
                        hook_events.machine, hook_events.session_id, hook_events.agent,
                        hook_events.event, hook_events.context_tokens,
                        hook_events.latency_us, hook_events.decision,
                        coalesce(hook_events.answer_chars, 0)
                 FROM hook_events{clause}
                 ORDER BY hook_events.id {direction} LIMIT ?"
            ),
            &parameters(&values),
            |row| {
                Ok(HookEventLogRow {
                    id: row.get(0)?,
                    ts: row.get(1)?,
                    session_key: row_context_key(row, 2)?,
                    event: row.get(5)?,
                    context_tokens: row
                        .get::<_, Option<i64>>(6)?
                        .map(|tokens| tokens.max(0) as u64),
                    latency_us: row.get::<_, i64>(7)?.max(0) as u64,
                    decision: row.get(8)?,
                    answer_chars: row.get::<_, i64>(9)?.max(0) as u64,
                })
            },
        )?;
        Ok(finish_page(entries, limit, |row| row.id))
    }

    /// One keyset-paginated page of `trigger_fires`.
    pub fn trigger_fires_log(
        &self,
        query: &LogQuery,
    ) -> Result<LogPage<TriggerFireLogRow>, StatsError> {
        self.trigger_fires_log_capped(query, PAGE_LIMIT_MAX)
    }

    /// One oldest-first batch of `trigger_fires` for streaming export.
    pub fn trigger_fires_batch(
        &self,
        filter: &Filter,
        after_id: Option<i64>,
        batch_size: usize,
    ) -> Result<Vec<TriggerFireLogRow>, StatsError> {
        let cap = batch_size.max(1);
        let query = LogQuery {
            filter: filter.clone(),
            memory: None,
            order: Order::Oldest,
            limit: cap,
            before: None,
            after: after_id,
        };
        Ok(self.trigger_fires_log_capped(&query, cap)?.entries)
    }

    fn trigger_fires_log_capped(
        &self,
        query: &LogQuery,
        max_limit: usize,
    ) -> Result<LogPage<TriggerFireLogRow>, StatsError> {
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        push_hook_log_conditions(query, "trigger_fires.rowid", &mut conditions, &mut values);
        if let Some(scope) = &query.filter.scope {
            conditions.push("trigger_fires.scope_id = ?".to_string());
            values.push(SqlValue::Text(scope.clone()));
        }
        let clause = where_of(&conditions);
        let direction = order_direction(query.order);
        let limit = query.limit.clamp(1, max_limit);
        values.push(SqlValue::Integer(limit as i64 + 1));
        let entries = self.rows(
            &format!(
                "SELECT trigger_fires.rowid, trigger_fires.event_id, hook_events.ts,
                        hook_events.machine, hook_events.session_id, hook_events.agent,
                        hook_events.event, hook_events.decision,
                        trigger_fires.scope_id, trigger_fires.field,
                        trigger_fires.pattern, trigger_fires.activated_new
                 FROM trigger_fires
                 JOIN hook_events ON hook_events.id = trigger_fires.event_id{clause}
                 ORDER BY trigger_fires.rowid {direction} LIMIT ?"
            ),
            &parameters(&values),
            |row| {
                Ok(TriggerFireLogRow {
                    id: row.get(0)?,
                    event_id: row.get(1)?,
                    ts: row.get(2)?,
                    session_key: row_context_key(row, 3)?,
                    event: row.get(6)?,
                    decision: row.get(7)?,
                    scope_id: row.get(8)?,
                    field: row.get(9)?,
                    pattern: row.get(10)?,
                    activated_new: row.get::<_, i64>(11)? != 0,
                })
            },
        )?;
        Ok(finish_page(entries, limit, |row| row.id))
    }

    /// One keyset-paginated page of `deliveries`.
    pub fn deliveries_log(&self, query: &LogQuery) -> Result<LogPage<DeliveryLogRow>, StatsError> {
        self.deliveries_log_capped(query, PAGE_LIMIT_MAX)
    }

    /// One oldest-first batch of `deliveries` for streaming export.
    pub fn deliveries_batch(
        &self,
        filter: &Filter,
        memory: Option<&str>,
        after_id: Option<i64>,
        batch_size: usize,
    ) -> Result<Vec<DeliveryLogRow>, StatsError> {
        let cap = batch_size.max(1);
        let query = LogQuery {
            filter: filter.clone(),
            memory: memory.map(str::to_string),
            order: Order::Oldest,
            limit: cap,
            before: None,
            after: after_id,
        };
        Ok(self.deliveries_log_capped(&query, cap)?.entries)
    }

    fn deliveries_log_capped(
        &self,
        query: &LogQuery,
        max_limit: usize,
    ) -> Result<LogPage<DeliveryLogRow>, StatsError> {
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        push_hook_log_conditions(query, "deliveries.rowid", &mut conditions, &mut values);
        if let Some(scope) = &query.filter.scope {
            conditions.push("deliveries.scope = ?".to_string());
            values.push(SqlValue::Text(scope.clone()));
        }
        if let Some(memory) = &query.memory {
            conditions.push("deliveries.memory = ?".to_string());
            values.push(SqlValue::Text(memory.clone()));
        }
        let clause = where_of(&conditions);
        let direction = order_direction(query.order);
        let limit = query.limit.clamp(1, max_limit);
        values.push(SqlValue::Integer(limit as i64 + 1));
        let entries = self.rows(
            &format!(
                "SELECT deliveries.rowid, deliveries.event_id, hook_events.ts,
                        hook_events.machine, hook_events.session_id, hook_events.agent,
                        hook_events.event, deliveries.memory, deliveries.form,
                        deliveries.reason, deliveries.scope,
                        coalesce(deliveries.chars, 0), deliveries.bytes
                 FROM deliveries
                 JOIN hook_events ON hook_events.id = deliveries.event_id{clause}
                 ORDER BY deliveries.rowid {direction} LIMIT ?"
            ),
            &parameters(&values),
            |row| {
                Ok(DeliveryLogRow {
                    id: row.get(0)?,
                    event_id: row.get(1)?,
                    ts: row.get(2)?,
                    session_key: row_context_key(row, 3)?,
                    event: row.get(6)?,
                    memory: row.get(7)?,
                    form: row.get(8)?,
                    reason: row.get(9)?,
                    scope: row.get(10)?,
                    chars: row.get::<_, i64>(11)?.max(0) as u64,
                    bytes: row.get::<_, i64>(12)?.max(0) as u64,
                })
            },
        )?;
        Ok(finish_page(entries, limit, |row| row.id))
    }

    /// One keyset-paginated page of `tool_calls`.
    pub fn tool_calls_log(&self, query: &LogQuery) -> Result<LogPage<ToolCallLogRow>, StatsError> {
        self.tool_calls_log_capped(query, PAGE_LIMIT_MAX)
    }

    /// One oldest-first batch of `tool_calls` for streaming export.
    pub fn tool_calls_batch(
        &self,
        filter: &Filter,
        memory: Option<&str>,
        after_id: Option<i64>,
        batch_size: usize,
    ) -> Result<Vec<ToolCallLogRow>, StatsError> {
        let cap = batch_size.max(1);
        let query = LogQuery {
            filter: filter.clone(),
            memory: memory.map(str::to_string),
            order: Order::Oldest,
            limit: cap,
            before: None,
            after: after_id,
        };
        Ok(self.tool_calls_log_capped(&query, cap)?.entries)
    }

    fn tool_calls_log_capped(
        &self,
        query: &LogQuery,
        max_limit: usize,
    ) -> Result<LogPage<ToolCallLogRow>, StatsError> {
        let mut conditions = Vec::new();
        let mut values = Vec::new();
        query
            .filter
            .push_window(&mut conditions, &mut values, "tool_calls.ts");
        match (&query.filter.session, query.filter.include_subagents) {
            (Some(session), _) if session.is_subagent() => {
                conditions.push("tool_calls.session_key = ?".to_string());
                values.push(SqlValue::Text(session.to_string()));
            }
            (Some(session), true) => {
                let session = session.session_context().to_string();
                let descendants = format!("{session}/");
                conditions.push(
                    "(tool_calls.session_key = ?
                      OR substr(tool_calls.session_key, 1, ?) = ?)"
                        .to_string(),
                );
                values.push(SqlValue::Text(session));
                values.push(SqlValue::Integer(descendants.chars().count() as i64));
                values.push(SqlValue::Text(descendants));
            }
            (Some(session), false) => {
                conditions.push("tool_calls.session_key = ?".to_string());
                values.push(SqlValue::Text(session.session_context().to_string()));
            }
            (None, true) => {}
            (None, false) => {
                conditions.push("tool_calls.session_key NOT LIKE '%/%/%'".to_string());
            }
        }
        if let Some(scope) = &query.filter.scope {
            conditions.push("tool_calls.scope = ?".to_string());
            values.push(SqlValue::Text(scope.clone()));
        }
        if let Some(memory) = &query.memory {
            conditions.push("tool_calls.memory = ?".to_string());
            values.push(SqlValue::Text(memory.clone()));
        }
        push_cursor_conditions(query, "tool_calls.id", &mut conditions, &mut values);
        let clause = where_of(&conditions);
        let direction = order_direction(query.order);
        let limit = query.limit.clamp(1, max_limit);
        values.push(SqlValue::Integer(limit as i64 + 1));
        let entries = self.rows(
            &format!(
                "SELECT tool_calls.id, tool_calls.ts, tool_calls.tool,
                        tool_calls.session_key, tool_calls.memory,
                        tool_calls.scope, tool_calls.ok
                 FROM tool_calls{clause}
                 ORDER BY tool_calls.id {direction} LIMIT ?"
            ),
            &parameters(&values),
            |row| {
                Ok(ToolCallLogRow {
                    id: row.get(0)?,
                    ts: row.get(1)?,
                    tool: row.get(2)?,
                    session_key: row.get(3)?,
                    memory: row.get(4)?,
                    scope: row.get(5)?,
                    ok: row.get::<_, i64>(6)? != 0,
                })
            },
        )?;
        Ok(finish_page(entries, limit, |row| row.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detects a conversion that truncates instead of rounding up, which would
    /// report a text that costs a token as costing none, and one that does not
    /// divide by the store's figure at all.
    ///
    /// Expectation source: the definition, `ceil(chars / characters_per_token)`,
    /// with the default divisor of 3.5, Anthropic's published figure for Claude.
    #[test]
    fn tokens_are_the_characters_over_the_divisor_rounded_up() {
        assert_eq!(tokens_of(0, 3.5), 0, "nothing delivered costs nothing");
        assert_eq!(tokens_of(1, 3.5), 1, "a character is already a token");
        assert_eq!(tokens_of(7, 3.5), 2, "two tokens exactly");
        assert_eq!(tokens_of(8, 3.5), 3, "a part of a token is a token");
        assert_eq!(tokens_of(35_000, 3.5), 10_000);
        assert_eq!(tokens_of(12, 4.0), 3, "another divisor is another figure");
        assert_eq!(tokens_of(12, 1.0), 12);
    }

    /// Detects a divisor of zero or below turning every figure into infinity, a
    /// negative count, or a panic: the setting is checked on the way in, and a
    /// file edited by hand can still carry one.
    #[test]
    fn a_divisor_that_is_not_a_positive_number_costs_a_token_per_character() {
        assert_eq!(tokens_of(10, 0.0), 10);
        assert_eq!(tokens_of(10, -3.5), 10);
        assert_eq!(tokens_of(10, f64::NAN), 10);
    }

    /// Detects a bucket that gives a line of two points for a week, or one point
    /// per minute for a month, either of which makes the chart unreadable.
    ///
    /// Expectation source: the rule that `auto` takes the coarsest bucket giving
    /// at least 20 points, stepping up again past 200: a week is 168 hours, a
    /// month is 30 days, an hour is 60 minutes.
    #[test]
    fn the_automatic_bucket_is_the_coarsest_one_that_gives_a_readable_number_of_points() {
        assert_eq!(Bucket::automatic(Duration::days(7)), Bucket::Hour);
        assert_eq!(Bucket::automatic(Duration::days(30)), Bucket::Day);
        assert_eq!(Bucket::automatic(Duration::hours(24)), Bucket::Hour);
        assert_eq!(Bucket::automatic(Duration::hours(1)), Bucket::Minute);
        assert_eq!(Bucket::automatic(Duration::hours(3)), Bucket::Minute);
    }

    /// Detects a window too short for any bucket to reach twenty points
    /// answered with nothing or with days, and one so long that days pass two
    /// hundred points answered with hours: the finest and the coarsest bucket
    /// are the ends of what there is.
    #[test]
    fn a_window_no_bucket_fits_is_given_the_finest_or_the_coarsest_bucket_there_is() {
        assert_eq!(Bucket::automatic(Duration::minutes(10)), Bucket::Minute);
        assert_eq!(Bucket::automatic(Duration::seconds(0)), Bucket::Minute);
        assert_eq!(Bucket::automatic(Duration::days(365 * 3)), Bucket::Day);
        assert_eq!(
            Bucket::automatic(Duration::hours(5)),
            Bucket::Hour,
            "300 minutes is past the ceiling, so the next bucket up is taken"
        );
    }

    /// Detects a bucket name the API accepts that the query has no notion of,
    /// and `auto` read as a bucket of its own rather than as a request to
    /// choose one.
    #[test]
    fn only_the_three_bucket_names_are_buckets_and_auto_is_not_one_of_them() {
        assert_eq!(Bucket::parse("minute"), Some(Bucket::Minute));
        assert_eq!(Bucket::parse("hour"), Some(Bucket::Hour));
        assert_eq!(Bucket::parse("day"), Some(Bucket::Day));
        assert_eq!(Bucket::parse("auto"), None);
        assert_eq!(Bucket::parse("week"), None);
        assert_eq!(Bucket::parse(""), None);
    }
}
