//! `GET /api/stats/*`: the aggregates of the statistics log.
//!
//! Thin HTTP adapters over [`crate::operations::stats`].

use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use chrono::{DateTime, Utc};
use serde::Deserialize;

use crate::app::AppState;
use crate::context::ContextKey;
use crate::operations::stats as stats_operations;
use crate::stats::{Bucket, Filter, StatsError, StatsReader, Window};

use super::Rejection;

/// The statistics routes, as paths under `/api`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/stats/memories", get(memories))
        .route("/stats/triggers", get(triggers))
        .route("/stats/scopes", get(scopes))
        .route("/stats/denies", get(denies))
        .route("/stats/latency", get(latency))
        .route("/stats/sessions", get(sessions))
        .route("/stats/summary", get(summary))
        .route("/stats/series", get(series))
        .route("/stats/session/{*rest}", get(session_series))
}

/// The window and the filters every report takes, as query parameters.
#[derive(Debug, Default, Deserialize)]
struct FilterQuery {
    from: Option<String>,
    to: Option<String>,
    session: Option<String>,
    scope: Option<String>,
    include_subagents: Option<String>,
}

impl FilterQuery {
    fn filter(&self) -> Result<Filter, Rejection> {
        Ok(Filter {
            window: Window {
                from: instant("from", self.from.as_deref())?,
                to: instant("to", self.to.as_deref())?,
            },
            session: match self.session.as_deref().filter(|key| !key.is_empty()) {
                None => None,
                Some(key) => Some(
                    ContextKey::parse(key)
                        .map_err(|error| Rejection::bad_request(error.to_string()))?,
                ),
            },
            scope: self
                .scope
                .as_deref()
                .filter(|scope| !scope.is_empty())
                .map(str::to_string),
            include_subagents: flag(
                "include_subagents",
                self.include_subagents.as_deref(),
                Filter::default().include_subagents,
            )?,
        })
    }
}

/// What a request for a series asks for, which is a filter and a bucket.
#[derive(Debug, Deserialize)]
struct SeriesQuery {
    #[serde(flatten)]
    filter: FilterQuery,
    bucket: Option<String>,
}

/// A `true` or `false` parameter, answering `absent` when the request left it
/// out or sent it empty.
pub(super) fn flag(name: &str, text: Option<&str>, absent: bool) -> Result<bool, Rejection> {
    match text.filter(|text| !text.is_empty()) {
        None => Ok(absent),
        Some("true") => Ok(true),
        Some("false") => Ok(false),
        Some(other) => Err(Rejection::bad_request(format!(
            "{name} must be `true` or `false`, not `{other}`"
        ))),
    }
}

/// One bound of the window, refused with the name of the parameter that could
/// not be read so that a caller knows which of the two to fix.
pub(super) fn instant(name: &str, text: Option<&str>) -> Result<Option<DateTime<Utc>>, Rejection> {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(text)
        .map(|instant| Some(instant.with_timezone(&Utc)))
        .map_err(|error| Rejection::bad_request(format!("{name} is not an RFC 3339 time: {error}")))
}

async fn memories(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FilterQuery>,
) -> Response {
    let filter = match query.filter() {
        Ok(filter) => filter,
        Err(rejection) => return rejection.into_response(),
    };
    super::answer(stats_operations::memories(&state, filter).await)
}

async fn triggers(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FilterQuery>,
) -> Response {
    let filter = match query.filter() {
        Ok(filter) => filter,
        Err(rejection) => return rejection.into_response(),
    };
    super::answer(stats_operations::triggers(&state, filter).await)
}

async fn scopes(State(state): State<Arc<AppState>>, Query(query): Query<FilterQuery>) -> Response {
    let filter = match query.filter() {
        Ok(filter) => filter,
        Err(rejection) => return rejection.into_response(),
    };
    super::answer(stats_operations::scopes(&state, filter).await)
}

async fn denies(State(state): State<Arc<AppState>>) -> Response {
    super::answer(stats_operations::denies(&state).await)
}

async fn latency(State(state): State<Arc<AppState>>) -> Response {
    super::answer(stats_operations::latency(&state).await)
}

async fn sessions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<FilterQuery>,
) -> Response {
    let filter = match query.filter() {
        Ok(filter) => filter,
        Err(rejection) => return rejection.into_response(),
    };
    super::answer(stats_operations::sessions(&state, filter).await)
}

async fn summary(State(state): State<Arc<AppState>>, Query(query): Query<FilterQuery>) -> Response {
    let filter = match query.filter() {
        Ok(filter) => filter,
        Err(rejection) => return rejection.into_response(),
    };
    super::answer(stats_operations::summary(&state, filter).await)
}

async fn series(State(state): State<Arc<AppState>>, Query(query): Query<SeriesQuery>) -> Response {
    let filter = match query.filter.filter() {
        Ok(filter) => filter,
        Err(rejection) => return rejection.into_response(),
    };
    let asked = query.bucket.as_deref().unwrap_or("auto");
    let chosen = match asked {
        "" | "auto" => None,
        name => match Bucket::parse(name) {
            Some(bucket) => Some(bucket),
            None => {
                return Rejection::bad_request(format!(
                    "bucket must be `auto`, `minute`, `hour` or `day`, not `{name}`"
                ))
                .into_response();
            }
        },
    };
    super::answer(stats_operations::series(&state, filter, chosen).await)
}

async fn session_series(
    State(state): State<Arc<AppState>>,
    Path(rest): Path<String>,
    Query(query): Query<FilterQuery>,
) -> Response {
    let Some(key) = series_key(&rest) else {
        return Rejection::not_found(format!(
            "/api/stats/session/{rest} is not a path this API answers"
        ))
        .into_response();
    };
    let key = match ContextKey::parse(&key) {
        Ok(key) => key,
        Err(error) => return Rejection::bad_request(error.to_string()).into_response(),
    };
    let window = match query.filter() {
        Ok(filter) => filter.window,
        Err(rejection) => return rejection.into_response(),
    };
    super::answer(stats_operations::session_series(&state, key, window).await)
}

/// The context key in a path under `/api/stats/session/`, whose last segment
/// selects the sub-resource the way `/api/contexts/` does.
fn series_key(rest: &str) -> Option<String> {
    let segments: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
    match segments.as_slice() {
        [.., "series"] if segments.len() >= 3 => Some(segments[..segments.len() - 1].join("/")),
        _ => None,
    }
}

/// Run one query against this server's own statistics log.
pub(crate) async fn read<T: Send + 'static>(
    state: &AppState,
    query: impl FnOnce(&StatsReader) -> Result<T, StatsError> + Send + 'static,
) -> Result<T, StatsError> {
    crate::stats::read(&state.stats, &state.config.stats_path, query).await
}

/// What a caller is told when the log itself cannot be read.
pub(crate) fn unreadable(error: StatsError) -> Response {
    tracing::error!("the statistics could not be read: {error}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(serde_json::json!({ "error": "the statistics could not be read" })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detects a split that takes the trailing `series` segment as part of the
    /// key, which would make every request a context nobody has been seen at,
    /// and one that drops a subagent's agent id from the key.
    #[test]
    fn the_trailing_segment_selects_the_series_and_the_rest_is_the_context_key() {
        assert_eq!(
            series_key("alpha/session-1/series"),
            Some("alpha/session-1".to_string())
        );
        assert_eq!(
            series_key("alpha/session-1/agent-7/series"),
            Some("alpha/session-1/agent-7".to_string())
        );
        assert_eq!(series_key("alpha/session-1"), None);
        assert_eq!(series_key("series"), None);
        assert_eq!(series_key(""), None);
    }
}
