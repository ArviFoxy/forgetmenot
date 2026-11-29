//! `GET /api/activations/export`: streaming NDJSON export of the scope
//! activation log.

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::app::AppState;
use crate::context::ContextKey;
use crate::context::registry::AgentDescription;
use crate::operations::OperationError;
use crate::stats::activations::{ActivationExportFilter, EXPORT_BATCH_SIZE};
use crate::stats::{StatsReader, Window};

use super::Rejection;
use super::stats::{flag, instant, unreadable};

/// Bounded channel capacity (number of serialized NDJSON batches in flight) so
/// backpressure from slow HTTP clients throttles the blocking SQLite reader.
const STREAM_CHANNEL_CAPACITY: usize = 8;

/// The activation export routes, mounted under `/api`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/activations/export", get(export))
}

#[derive(Debug, Default, Deserialize)]
struct ExportQuery {
    from: Option<String>,
    to: Option<String>,
    session: Option<String>,
    scope: Option<String>,
    include_subagents: Option<String>,
    include_messages: Option<String>,
}

impl ExportQuery {
    fn filter(&self) -> Result<ActivationExportFilter, Rejection> {
        Ok(ActivationExportFilter {
            context: match self.session.as_deref().filter(|key| !key.is_empty()) {
                None => None,
                Some(key) => Some(
                    ContextKey::parse(key)
                        .map_err(|error| Rejection::bad_request(error.to_string()))?,
                ),
            },
            include_subagents: flag("include_subagents", self.include_subagents.as_deref(), true)?,
            scope: self
                .scope
                .as_deref()
                .filter(|scope| !scope.is_empty())
                .map(str::to_string),
            window: Window {
                from: instant("from", self.from.as_deref())?,
                to: instant("to", self.to.as_deref())?,
            },
            include_messages: flag("include_messages", self.include_messages.as_deref(), false)?,
        })
    }
}

/// `GET /api/activations/export`: stream matching activation entries as
/// newline-delimited JSON (`application/x-ndjson`), oldest first.
async fn export(State(state): State<Arc<AppState>>, Query(query): Query<ExportQuery>) -> Response {
    if !state.activations.is_on() {
        return OperationError::ActivationLogOff.into_response();
    }
    let filter = match query.filter() {
        Ok(filter) => filter,
        Err(rejection) => return rejection.into_response(),
    };
    state.stats.flush().await;

    // Open the reader before sending 200 headers so an unreadable database is
    // reported as a proper 500 JSON error rather than an empty stream.
    let path = state.config.stats_path.clone();
    let reader = match tokio::task::spawn_blocking(move || StatsReader::open(&path)).await {
        Ok(Ok(reader)) => reader,
        Ok(Err(error)) => return unreadable(error),
        Err(error) => {
            tracing::error!("export task could not start: {error}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(serde_json::json!({ "error": "the statistics could not be read" })),
            )
                .into_response();
        }
    };

    // Snapshot live subagent metadata once so streamed entries carry
    // `agent_type` and `task` just like `scope_activations`.
    let agents: BTreeMap<String, AgentDescription> = state
        .contexts
        .snapshot(state.clock.now())
        .await
        .contexts
        .into_iter()
        .filter(|record| record.key.is_subagent())
        .map(|record| {
            (
                record.key.to_string(),
                AgentDescription {
                    agent_type: record.state.agent_type,
                    task: record.state.task,
                },
            )
        })
        .collect();

    let (sender, receiver) = mpsc::channel::<Result<Bytes, io::Error>>(STREAM_CHANNEL_CAPACITY);
    tokio::task::spawn_blocking(move || {
        stream_batches(reader, &filter, &agents, sender);
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
        .body(Body::from_stream(ReceiverStream::new(receiver)))
        .expect("a valid response with static headers builds")
}

fn stream_batches(
    reader: StatsReader,
    filter: &ActivationExportFilter,
    agents: &BTreeMap<String, AgentDescription>,
    sender: mpsc::Sender<Result<Bytes, io::Error>>,
) {
    let mut after_id: Option<i64> = None;
    loop {
        let mut batch = match reader.activations_batch(filter, after_id, EXPORT_BATCH_SIZE) {
            Ok(batch) => batch,
            Err(error) => {
                let _ = sender.blocking_send(Err(io::Error::other(error)));
                return;
            }
        };
        if batch.is_empty() {
            return;
        }
        after_id = batch.last().map(|row| row.entry.id);
        let mut chunk = Vec::with_capacity(batch.len() * 256);
        for row in &mut batch {
            if let Some(agent) = agents.get(&row.entry.context) {
                row.entry.agent_type = agent.agent_type.clone();
                row.entry.task = agent.task.clone();
            }
            if let Err(error) = serde_json::to_writer(&mut chunk, row) {
                let _ = sender.blocking_send(Err(io::Error::other(error)));
                return;
            }
            chunk.push(b'\n');
        }
        if sender.blocking_send(Ok(Bytes::from(chunk))).is_err() {
            // Client disconnected.
            return;
        }
        if batch.len() < EXPORT_BATCH_SIZE {
            return;
        }
    }
}
