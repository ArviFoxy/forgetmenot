//! Statistics reports and paginated raw log reads.
//!
//! Both the JSON API (`GET /api/stats/*`) and the MCP statistics tools
//! (`stats_report`, `stats_log`) call the functions here, so token conversion,
//! automatic bucketing, live-context counts, and catalog memory counts are
//! computed in one place.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::app::AppState;
use crate::context::ContextKey;
use crate::stats::{
    Bucket, DeliveryLogRow, DenyDayRow, Filter, HookEventLogRow, LatencyRow, LogPage, LogQuery,
    MemoryStatsRow, ScopeStatsRow, SessionStatsRow, StatsError, StatsReader, SummaryRow,
    ToolCallLogRow, TriggerFireLogRow, TriggerStatsRow, Window, tokens_of,
};
use crate::store::ScopeId;

use super::{OperationError, scope_index};

/// The summary: one row per window, with the contexts live now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Summary {
    pub windows: Vec<SummaryWindow>,
    pub live_contexts: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SummaryWindow {
    #[serde(flatten)]
    pub row: SummaryRow,
    pub tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Series {
    /// The bucket the points are in, which is the one `auto` chose when the
    /// request asked for one.
    pub bucket: String,
    pub points: Vec<SeriesPoint>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SeriesPoint {
    pub t: String,
    pub tokens: u64,
    pub deliveries: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionEventPoint {
    pub t: String,
    pub event: String,
    pub context_tokens: Option<u64>,
    pub tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MemoryTokensRow {
    #[serde(flatten)]
    pub row: MemoryStatsRow,
    pub tokens: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScopeTokensRow {
    #[serde(flatten)]
    pub row: ScopeStatsRow,
    pub tokens: u64,
    /// The tokens one delivery of this scope's section cost on average.
    pub tokens_per_delivery: f64,
    /// Memories the catalog gives this scope now.
    pub memories: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionTokensRow {
    #[serde(flatten)]
    pub row: SessionStatsRow,
    pub tokens: u64,
}

/// Which aggregated statistics report to compute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatsReportKind {
    Summary,
    Memories,
    Triggers,
    Scopes,
    Sessions,
    Denies,
    Latency,
    Series,
    SessionSeries,
}

/// Parameters for [`stats_report`].
#[derive(Clone, Debug)]
pub struct StatsReportRequest {
    pub kind: StatsReportKind,
    pub filter: Filter,
    /// Bucket size for `Series`; `None` selects automatically.
    pub bucket: Option<Bucket>,
}

/// Output of [`stats_report`], serialized transparently as the chosen report's
/// native JSON shape.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum StatsReportOutput {
    Summary(Summary),
    Memories(Vec<MemoryTokensRow>),
    Triggers(Vec<TriggerStatsRow>),
    Scopes(Vec<ScopeTokensRow>),
    Sessions(Vec<SessionTokensRow>),
    Denies(Vec<DenyDayRow>),
    Latency(Vec<LatencyRow>),
    Series(Series),
    SessionSeries(Vec<SessionEventPoint>),
}

/// Which raw statistics table [`stats_log`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogTable {
    HookEvents,
    TriggerFires,
    Deliveries,
    ToolCalls,
}

/// Output of [`stats_log`], serialized transparently as `{ entries, next }`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum LogReport {
    HookEvents(LogPage<HookEventLogRow>),
    TriggerFires(LogPage<TriggerFireLogRow>),
    Deliveries(LogPage<DeliveryLogRow>),
    ToolCalls(LogPage<ToolCallLogRow>),
}

/// Dispatch one aggregated report by kind.
pub async fn stats_report(
    state: &AppState,
    request: StatsReportRequest,
) -> Result<StatsReportOutput, OperationError> {
    match request.kind {
        StatsReportKind::Summary => Ok(StatsReportOutput::Summary(
            summary(state, request.filter).await?,
        )),
        StatsReportKind::Memories => Ok(StatsReportOutput::Memories(
            memories(state, request.filter).await?,
        )),
        StatsReportKind::Triggers => Ok(StatsReportOutput::Triggers(
            triggers(state, request.filter).await?,
        )),
        StatsReportKind::Scopes => Ok(StatsReportOutput::Scopes(
            scopes(state, request.filter).await?,
        )),
        StatsReportKind::Sessions => Ok(StatsReportOutput::Sessions(
            sessions(state, request.filter).await?,
        )),
        StatsReportKind::Denies => Ok(StatsReportOutput::Denies(denies(state).await?)),
        StatsReportKind::Latency => Ok(StatsReportOutput::Latency(latency(state).await?)),
        StatsReportKind::Series => Ok(StatsReportOutput::Series(
            series(state, request.filter, request.bucket).await?,
        )),
        StatsReportKind::SessionSeries => {
            let key = request.filter.session.ok_or_else(|| {
                OperationError::UnknownContext(
                    "session is required when report is `session_series`".to_string(),
                )
            })?;
            Ok(StatsReportOutput::SessionSeries(
                session_series(state, key, request.filter.window).await?,
            ))
        }
    }
}

/// Read one keyset-paginated slice of a raw statistics log table.
pub async fn stats_log(
    state: &AppState,
    table: LogTable,
    query: LogQuery,
) -> Result<LogReport, OperationError> {
    match table {
        LogTable::HookEvents => {
            let page = read(state, move |reader| reader.hook_events_log(&query)).await?;
            Ok(LogReport::HookEvents(page))
        }
        LogTable::TriggerFires => {
            let page = read(state, move |reader| reader.trigger_fires_log(&query)).await?;
            Ok(LogReport::TriggerFires(page))
        }
        LogTable::Deliveries => {
            let page = read(state, move |reader| reader.deliveries_log(&query)).await?;
            Ok(LogReport::Deliveries(page))
        }
        LogTable::ToolCalls => {
            let page = read(state, move |reader| reader.tool_calls_log(&query)).await?;
            Ok(LogReport::ToolCalls(page))
        }
    }
}

/// What each memory was shown for, with index lines and full bodies apart, and
/// what it cost in tokens.
pub async fn memories(
    state: &AppState,
    filter: Filter,
) -> Result<Vec<MemoryTokensRow>, OperationError> {
    let divisor = characters_per_token(state).await?;
    let rows = read(state, move |reader| reader.memory_stats(&filter)).await?;
    Ok(rows
        .into_iter()
        .map(|row| MemoryTokensRow {
            tokens: tokens_of(row.chars, divisor),
            row,
        })
        .collect())
}

/// What each trigger pattern did.
pub async fn triggers(
    state: &AppState,
    filter: Filter,
) -> Result<Vec<TriggerStatsRow>, OperationError> {
    Ok(read(state, move |reader| reader.trigger_stats(&filter)).await?)
}

/// What each scope did, what its sections cost, how many memories it holds now,
/// and how many live contexts work in it.
pub async fn scopes(
    state: &AppState,
    filter: Filter,
) -> Result<Vec<ScopeTokensRow>, OperationError> {
    let active_sets = active_scope_sets(state).await;
    let existing: BTreeSet<ScopeId> = scope_index(state)
        .await?
        .into_iter()
        .map(|row| row.id)
        .collect();
    let catalog = state.store.snapshot().await?;
    let divisor = catalog.settings().characters_per_token;
    let mut held: BTreeMap<String, u64> = BTreeMap::new();
    for memory in catalog.memories() {
        *held.entry(memory.scope().to_string()).or_default() += 1;
    }
    let rows = read(state, move |reader| {
        reader.scope_stats(&filter, &active_sets, &existing)
    })
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let tokens = tokens_of(row.chars, divisor);
            ScopeTokensRow {
                tokens,
                tokens_per_delivery: match row.deliveries {
                    0 => 0.0,
                    deliveries => tokens as f64 / deliveries as f64,
                },
                memories: held.get(&row.scope_id).copied().unwrap_or(0),
                row,
            }
        })
        .collect())
}

/// Stopped tool calls per day, against every event of that day.
pub async fn denies(state: &AppState) -> Result<Vec<DenyDayRow>, OperationError> {
    Ok(read(state, |reader| reader.deny_days()).await?)
}

/// How long the server took to answer each kind of event.
pub async fn latency(state: &AppState) -> Result<Vec<LatencyRow>, OperationError> {
    Ok(read(state, |reader| reader.latency()).await?)
}

/// What each session was delivered, and the context size its main context's
/// last event reported.
pub async fn sessions(
    state: &AppState,
    filter: Filter,
) -> Result<Vec<SessionTokensRow>, OperationError> {
    let divisor = characters_per_token(state).await?;
    let rows = read(state, move |reader| reader.session_stats(&filter)).await?;
    Ok(rows
        .into_iter()
        .map(|row| SessionTokensRow {
            tokens: tokens_of(row.chars, divisor),
            row,
        })
        .collect())
}

/// What was delivered, answered, held and forgotten over the last five minutes,
/// hour, day and week, with the contexts live now.
pub async fn summary(state: &AppState, filter: Filter) -> Result<Summary, OperationError> {
    let divisor = characters_per_token(state).await?;
    let live_contexts = active_scope_sets(state).await.len() as u64;
    let now = state.clock.now();
    let rows = read(state, move |reader| reader.summary(&filter, now)).await?;
    Ok(Summary {
        windows: rows
            .into_iter()
            .map(|row| SummaryWindow {
                tokens: tokens_of(row.chars, divisor),
                row,
            })
            .collect(),
        live_contexts,
    })
}

/// Delivered tokens per bucket over the window, for one session or one scope
/// when the filter names one.
pub async fn series(
    state: &AppState,
    filter: Filter,
    chosen: Option<Bucket>,
) -> Result<Series, OperationError> {
    let divisor = characters_per_token(state).await?;
    let now = state.clock.now();
    Ok(read(state, move |reader| {
        let bucket = match chosen {
            Some(bucket) => bucket,
            None => Bucket::automatic(automatic_span(reader, &filter, now)?),
        };
        Ok(Series {
            bucket: bucket.as_str().to_string(),
            points: reader
                .series(&filter, bucket)?
                .into_iter()
                .map(|point| SeriesPoint {
                    t: point.t,
                    tokens: tokens_of(point.chars, divisor),
                    deliveries: point.deliveries,
                })
                .collect(),
        })
    })
    .await?)
}

/// Every hook event of the one context `key` names, with the context size it
/// reported and the tokens its answer carried.
pub async fn session_series(
    state: &AppState,
    key: ContextKey,
    window: Window,
) -> Result<Vec<SessionEventPoint>, OperationError> {
    let divisor = characters_per_token(state).await?;
    let named = key.to_string();
    let rows = read(state, move |reader| reader.session_series(&key, window)).await?;
    if rows.is_empty() {
        return Err(OperationError::NotFound(format!(
            "the log has no events of {named}"
        )));
    }
    Ok(rows
        .into_iter()
        .map(|row| SessionEventPoint {
            t: row.t,
            event: row.event,
            context_tokens: row.context_tokens,
            tokens: tokens_of(row.answer_chars, divisor),
        })
        .collect())
}

/// The span `auto` chooses its bucket from: the window the request named, or
/// the span of the events it selects when it named none.
fn automatic_span(
    reader: &StatsReader,
    filter: &Filter,
    now: DateTime<Utc>,
) -> Result<Duration, StatsError> {
    let recorded = reader.span(filter)?;
    let parse = |text: &str| {
        DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|instant| instant.with_timezone(&Utc))
    };
    let from = filter
        .window
        .from
        .or_else(|| recorded.as_ref().and_then(|(first, _)| parse(first)));
    let to = filter
        .window
        .to
        .or_else(|| recorded.as_ref().and_then(|(_, last)| parse(last)))
        .unwrap_or(now);
    Ok(match from {
        Some(from) => to - from,
        None => Duration::zero(),
    })
}

async fn characters_per_token(state: &AppState) -> Result<f64, OperationError> {
    let catalog = state.store.snapshot().await?;
    Ok(catalog.settings().characters_per_token)
}

async fn active_scope_sets(state: &AppState) -> Vec<BTreeSet<ScopeId>> {
    state
        .contexts
        .snapshot(state.clock.now())
        .await
        .contexts
        .into_iter()
        .map(|record| record.state.active)
        .collect()
}

async fn read<T: Send + 'static>(
    state: &AppState,
    query: impl FnOnce(&StatsReader) -> Result<T, StatsError> + Send + 'static,
) -> Result<T, StatsError> {
    crate::stats::read(&state.stats, &state.config.stats_path, query).await
}
