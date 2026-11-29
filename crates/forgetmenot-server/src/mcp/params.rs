//! The parameters the MCP tools take.
//!
//! Each struct derives `Deserialize` and `JsonSchema`, so the doc comment on a
//! field is the description the model reads in the tool's input schema. The
//! store's own types are not used here: a parameter is text the model wrote, and
//! the schema has to say which words are accepted before any of it reaches the
//! operations layer.

use rmcp::ErrorData;
// Imported under its own name as well: the derive writes `schemars::` paths, and
// this crate does not depend on schemars other than through rmcp.
use rmcp::schemars::{self, JsonSchema};
use serde::Deserialize;

use crate::context::ContextKey;
use crate::operations::stats::{LogTable, StatsReportKind};
use crate::stats::Bucket;
use crate::stats::activations::Order;
use crate::store::memory::MemorySource;
use crate::store::scope::{Forget, Trigger, TriggerField, TriggerOn};

/// Who a memory came from.
///
/// Free text rather than a choice of two: the conventional values are `user`,
/// the person who did not ask for it to be rewritten, and `assistant`, the
/// model itself, and any other value a person or another tool keeps in the file
/// is stored and read back as it was written.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct RequestedSource(String);

impl From<RequestedSource> for MemorySource {
    fn from(source: RequestedSource) -> Self {
        MemorySource::new(source.0)
    }
}

/// The `metadata` keys forgetmenot does not interpret, as a write sends them.
pub type RequestedMetadata = serde_json::Map<String, serde_json::Value>;

/// Which memories to list.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryIndexParams {
    /// Only memories in this scope; every memory when this is absent.
    #[serde(default)]
    pub scope: Option<String>,
    /// True lists only pinned memories and false only the others; every memory
    /// when this is absent.
    #[serde(default)]
    pub pinned: Option<bool>,
}

/// Which memory to read, and for whom.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryGetParams {
    /// The memory id, as the index reports it: `widget-naming`, or
    /// `sessions/<machine>/<session-id>/<name>` for a session's own note.
    pub id: String,
    /// The calling session's key. Given it, reading the body counts as the
    /// memory having been delivered to this session, so it is not repeated at
    /// the next hook event until it changes.
    #[serde(default)]
    pub session_key: Option<String>,
}

/// Which memory's git record to read: its history, or its blame.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryIdParams {
    /// The memory id, as the index reports it: `widget-naming`, or
    /// `sessions/<machine>/<session-id>/<name>` for a session's own note.
    pub id: String,
}

/// One memory to write.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryPutParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The memory id, which is the file the memory lives in. A new id creates a
    /// memory; an id that exists replaces the version named by `base_version`.
    pub id: String,
    /// The one-line description that is this memory's index entry.
    pub description: String,
    /// True pins the memory: its whole text is shown in every session while its
    /// scope is active. False, or absent, shows its description, and the text
    /// is read with memory_get.
    #[serde(default)]
    pub pinned: Option<bool>,
    /// The one scope id this memory is delivered in. A memory under
    /// `sessions/<machine>/<session-id>/` takes its own session scope.
    pub scope: String,
    /// Who the memory came from: `user` or `assistant` by convention, and any
    /// other value is kept as it was written.
    pub source: RequestedSource,
    /// The other `metadata` keys of the memory's file, Claude Code's own `type`
    /// and any other key a person or a tool keeps in the frontmatter, which
    /// replace the ones the memory carries. Leave it out to keep them.
    #[serde(default)]
    pub metadata: Option<RequestedMetadata>,
    /// The memory itself, as markdown.
    pub body: String,
    /// The commit's title line: one line, at most 72 characters, saying what
    /// changed.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// The version this write replaces, as `memory_get` reported it. Absent
    /// creates a memory at an id that is free.
    #[serde(default)]
    pub base_version: Option<String>,
    /// A branch from `branch_create`. With it the write is committed to that
    /// branch instead of to main, so no session is delivered anything until the
    /// branch is landed.
    #[serde(default)]
    pub branch: Option<String>,
}

/// One memory to delete.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryDeleteParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The memory id to delete.
    pub id: String,
    /// The commit's title line: one line, at most 72 characters, saying why the
    /// memory is no longer in force.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// The version this write removes, as `memory_get` reported it. Absent
    /// deletes whatever version the store holds now.
    #[serde(default)]
    pub base_version: Option<String>,
    /// A branch from `branch_create`. With it the deletion is committed to that
    /// branch instead of to main, so the memory keeps being delivered until the
    /// branch is landed.
    #[serde(default)]
    pub branch: Option<String>,
}

/// One snippet of one memory's body to replace.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryReplaceTextParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The memory id whose body is edited.
    pub id: String,
    /// The exact text to replace, copied from the body as `memory_get` reported
    /// it. It is matched literally, not as a pattern.
    pub old_string: String,
    /// What to put in its place.
    pub new_string: String,
    /// Replace every occurrence. Without it, a snippet that appears more than
    /// once is refused rather than one of them being picked.
    #[serde(default)]
    pub replace_all: bool,
    /// The commit's title line: one line, at most 72 characters, saying what
    /// changed.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// The version this write replaces. Absent edits whatever version the store
    /// holds now.
    #[serde(default)]
    pub base_version: Option<String>,
    /// A branch from `branch_create`. With it the write is committed to that
    /// branch instead of to main.
    #[serde(default)]
    pub branch: Option<String>,
}

/// The fields of one memory to set, leaving its body alone.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemorySetFieldsParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The memory id whose fields are set.
    pub id: String,
    /// The one-line description that is this memory's index entry.
    #[serde(default)]
    pub description: Option<String>,
    /// True pins the memory, so that its whole text is shown while its scope
    /// is active; false unpins it, so that its description is shown.
    #[serde(default)]
    pub pinned: Option<bool>,
    /// The one scope id this memory is delivered in, replacing the one it has.
    #[serde(default)]
    pub scope: Option<String>,
    /// Who the memory came from: `user` or `assistant` by convention, and any
    /// other value is kept as it was written.
    #[serde(default)]
    pub source: Option<RequestedSource>,
    /// The other `metadata` keys of the memory's file, Claude Code's own `type`
    /// and any other key a person or a tool keeps in the frontmatter. A key
    /// given is added or replaced, a key given as null is removed, and a key
    /// not given keeps its value.
    #[serde(default)]
    pub metadata: Option<RequestedMetadata>,
    /// The commit's title line: one line, at most 72 characters, saying what
    /// changed.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// The version this write replaces. Absent edits whatever version the store
    /// holds now.
    #[serde(default)]
    pub base_version: Option<String>,
    /// A branch from `branch_create`. With it the write is committed to that
    /// branch instead of to main.
    #[serde(default)]
    pub branch: Option<String>,
}

/// One memory to move to another id.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MemoryRenameParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The memory id as it is now.
    pub from: String,
    /// The memory id it takes. It has to be free.
    pub to: String,
    /// The commit's title line: one line, at most 72 characters, saying what
    /// changed.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// The version this write moves. Absent moves whatever version the store
    /// holds now.
    #[serde(default)]
    pub base_version: Option<String>,
    /// A branch from `branch_create`. With it the move is committed to that
    /// branch instead of to main.
    #[serde(default)]
    pub branch: Option<String>,
}

/// Which scope's file to read.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScopeGetParams {
    /// The scope id, as `scope_index` reports it. `global`, `machine:<name>`
    /// and `session:<machine>/<session-id>` have no file, so there is nothing
    /// to read for them.
    pub id: String,
}

/// Which text a trigger's pattern is matched against.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestedTriggerField {
    /// What the user wrote.
    UserMessage,
    /// What the agent wrote.
    AssistantMessage,
    /// What another agent wrote to this context: a subagent's report handed
    /// back to its session, and the task a subagent was given.
    AgentMessage,
    /// The name of a tool the agent called.
    ToolName,
    /// The parameters a tool was called with.
    ToolInput,
    /// What a tool answered.
    ToolResult,
    /// The working directory of the session's shell, wherever the agent's `cd`
    /// last took it.
    ShellDirectory,
    /// The directory `claude` was started in, which never moves.
    SessionDirectory,
    /// Every one of the texts above.
    Any,
}

impl From<RequestedTriggerField> for TriggerField {
    fn from(field: RequestedTriggerField) -> Self {
        match field {
            RequestedTriggerField::UserMessage => TriggerField::UserMessage,
            RequestedTriggerField::AssistantMessage => TriggerField::AssistantMessage,
            RequestedTriggerField::AgentMessage => TriggerField::AgentMessage,
            RequestedTriggerField::ToolName => TriggerField::ToolName,
            RequestedTriggerField::ToolInput => TriggerField::ToolInput,
            RequestedTriggerField::ToolResult => TriggerField::ToolResult,
            RequestedTriggerField::ShellDirectory => TriggerField::ShellDirectory,
            RequestedTriggerField::SessionDirectory => TriggerField::SessionDirectory,
            RequestedTriggerField::Any => TriggerField::Any,
        }
    }
}

/// Which text or texts a trigger's pattern is matched against: one field name
/// (or `any`), or a non-empty list of distinct concrete field names.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RequestedTriggerOn {
    /// One field name, or `any` for every text the hook sees.
    One(RequestedTriggerField),
    /// Several distinct concrete field names (cannot be empty or include `any`).
    Many(Vec<RequestedTriggerField>),
}

impl From<RequestedTriggerOn> for TriggerOn {
    fn from(on: RequestedTriggerOn) -> Self {
        match on {
            RequestedTriggerOn::One(field) => TriggerOn::One(field.into()),
            RequestedTriggerOn::Many(fields) => {
                TriggerOn::Many(fields.into_iter().map(Into::into).collect())
            }
        }
    }
}

/// One regex that turns a scope on.
#[derive(Clone, Debug, Deserialize, JsonSchema)]
pub struct RequestedTrigger {
    /// The text or texts this trigger is matched against: one of `user_message`,
    /// `assistant_message`, `agent_message`, `tool_name`, `tool_input`,
    /// `tool_result`, `shell_directory`, `session_directory` or `any`, or a
    /// non-empty list of distinct concrete field names such as
    /// `["user_message", "agent_message"]`. Leave it out to match every text,
    /// which is what `any` means.
    #[serde(default)]
    pub on: Option<RequestedTriggerOn>,
    /// The pattern, in the syntax of Rust's `regex` crate. A pattern that does
    /// not compile is refused and nothing is written.
    pub pattern: String,
    /// The machine this trigger is limited to: it fires when the session runs
    /// on that machine and the pattern matches. Leave it out to fire on every
    /// machine.
    #[serde(default)]
    pub machine: Option<String>,
}

impl From<RequestedTrigger> for Trigger {
    fn from(trigger: RequestedTrigger) -> Self {
        Self {
            on: trigger.on.map(Into::into),
            pattern: trigger.pattern,
            machine: trigger.machine,
        }
    }
}

/// When a scope turns itself off in a session.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
pub struct RequestedForget {
    /// The context tokens since the scope was last turned on, by a trigger
    /// match or by `session_scope_on`, after which it is turned off there. At
    /// least 1; a scope that stays on until the agent turns it off carries no
    /// forget rule at all.
    pub tokens_since_trigger: u64,
}

impl From<RequestedForget> for Forget {
    fn from(forget: RequestedForget) -> Self {
        Self {
            tokens_since_trigger: forget.tokens_since_trigger,
        }
    }
}

/// One scope's file to write.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScopePutParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The scope id, which is the file the scope lives in: lowercase letters,
    /// digits and dashes. An id with no file creates a scope; an id that has
    /// one replaces the version named by `base_version`.
    pub id: String,
    /// The scopes that are on whenever this one is, each of which has to be a
    /// scope of this store. The whole file is written, so this is the list the
    /// scope keeps, not an addition to it; send an empty list for a scope that
    /// implies nothing.
    pub implies: Vec<String>,
    /// The regexes that turn this scope on. The whole file is written, so this
    /// is the list the scope keeps, not an addition to it; send an empty list
    /// for a scope only the agent turns on.
    pub triggers: Vec<RequestedTrigger>,
    /// The scope's own message: a short text delivered in full whenever the
    /// scope becomes active, like a pinned memory of the scope, so that a
    /// scope with one short note needs no memory file for it. Leave it out for a
    /// scope that delivers nothing of its own.
    #[serde(default)]
    pub message: Option<String>,
    /// When the scope turns itself off in a session. Leave it out for a scope
    /// that stays on until the agent turns it off.
    #[serde(default)]
    pub forget: Option<RequestedForget>,
    /// The commit's title line: one line, at most 72 characters, saying what
    /// changed. The scope's own text is `message`.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// The version this write replaces, as `scope_get` reported it. Absent
    /// creates a scope at an id that has no file.
    #[serde(default)]
    pub base_version: Option<String>,
    /// A branch from `branch_create`. With it the write is committed to that
    /// branch instead of to main, so the scope reaches no session until the
    /// branch is landed.
    #[serde(default)]
    pub branch: Option<String>,
}

/// One scope's file to delete.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScopeDeleteParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The scope id to delete.
    pub id: String,
    /// The commit's title line: one line, at most 72 characters, saying why the
    /// scope is gone.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// The version this write removes, as `scope_get` reported it. Absent
    /// deletes whatever version the store holds now.
    #[serde(default)]
    pub base_version: Option<String>,
    /// A branch from `branch_create`. With it the deletion is committed to that
    /// branch instead of to main, so the scope keeps working until the branch
    /// is landed.
    #[serde(default)]
    pub branch: Option<String>,
}

/// Which session is opening a branch.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BranchCreateParams {
    /// The calling session's key, recorded as the branch's owner.
    pub session_key: String,
}

/// Which branch a call is about.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BranchParams {
    /// The branch name `branch_create` answered with, as `tx/<name>`.
    pub branch: String,
}

/// Which branch to land, and as what commit.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct BranchLandParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The branch name `branch_create` answered with, as `tx/<name>`.
    pub branch: String,
    /// The title line of the one commit every write on the branch becomes: one
    /// line, at most 72 characters, saying what the whole change did.
    pub commit_title: String,
    /// The rest of that commit's message: why the change was made and anything
    /// the title has no room for, in as many lines as it needs. Leave it out
    /// when the title says everything. The body each write on the branch was
    /// given is kept beneath its title in the commit either way.
    #[serde(default)]
    pub commit_body: Option<String>,
}

/// Which setting to change, and to what.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SettingsSetParams {
    /// The calling session's key, recorded as the commit's author.
    pub session_key: String,
    /// The setting to change, one of the keys `settings_get` reports.
    pub key: String,
    /// The new value, of the type `settings_get` gives for this key: a number,
    /// a bool, null, or a list of tool names.
    pub value: serde_json::Value,
    /// The commit's title line: one line, at most 72 characters, saying what the
    /// new behaviour is for.
    pub commit_title: String,
    /// The rest of the commit message: why the change was made and anything the
    /// title has no room for, in as many lines as it needs. Leave it out when
    /// the title says everything.
    #[serde(default)]
    pub commit_body: Option<String>,
    /// A branch from `branch_create`. With it the change is committed to that
    /// branch instead of to main, so no session behaves differently until the
    /// branch is landed.
    #[serde(default)]
    pub branch: Option<String>,
}

/// Which end of the activation log a page starts from.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestedOrder {
    /// The oldest entry first; the next page is read with `after`.
    Oldest,
    /// The newest entry first; the next page is read with `before`.
    Newest,
}

impl From<RequestedOrder> for Order {
    fn from(order: RequestedOrder) -> Self {
        match order {
            RequestedOrder::Oldest => Order::Oldest,
            RequestedOrder::Newest => Order::Newest,
        }
    }
}

/// Which entries of the scope activation log to list.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScopeActivationsParams {
    /// Only this context: `machine/session-id` for a session, together with
    /// its subagents unless `include_subagents` is false, or
    /// `machine/session-id/agent-id` for that one subagent. Every context when
    /// absent.
    #[serde(default)]
    pub session: Option<String>,
    /// Whether the entries of a session's subagents are listed with the
    /// session's own; true when absent.
    #[serde(default)]
    pub include_subagents: Option<bool>,
    /// Only entries of this scope id.
    #[serde(default)]
    pub scope: Option<String>,
    /// Only entries at or after this time, in ISO 8601 with an offset, such as
    /// `2026-10-04T12:00:00Z`.
    #[serde(default)]
    pub from: Option<String>,
    /// Only entries at or before this time, in the same form as `from`.
    #[serde(default)]
    pub to: Option<String>,
    /// `newest` first, which is the default, or `oldest` first.
    #[serde(default)]
    pub order: Option<RequestedOrder>,
    /// How many entries to list, at most 200; 50 when absent.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Only entries with an id below this one: the `next` of a page read
    /// newest first.
    #[serde(default)]
    pub before: Option<i64>,
    /// Only entries with an id above this one: the `next` of a page read
    /// oldest first.
    #[serde(default)]
    pub after: Option<i64>,
}

/// Which entry of the scope activation log to read.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScopeActivationGetParams {
    /// The entry's id, as `scope_activations` lists it, or as an implied or
    /// inherited entry names the entry it follows from.
    pub id: i64,
}

/// Which session is asking.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SessionParams {
    /// The calling session's key, printed in this session's first hook context
    /// as `machine/session-id`, or `machine/session-id/agent-id` in a subagent.
    pub session_key: String,
}

/// Which session, and which scopes of it.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SessionScopeParams {
    /// The calling session's key, printed in this session's first hook context.
    pub session_key: String,
    /// The scope ids to turn on or off, as `session_scopes` lists them, all in
    /// one call. One scope is a list of one.
    pub scopes: Vec<String>,
}

/// Which session, which scopes of it to turn off, and whether to keep them off.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SessionScopeOffParams {
    /// The calling session's key, printed in this session's first hook context.
    pub session_key: String,
    /// The scope ids to turn off, as `session_scopes` lists them, all in one
    /// call. One scope is a list of one.
    pub scopes: Vec<String>,
    /// Keep the scopes off for the rest of this session: no trigger, implying
    /// scope or inheritance turns them on again, and a subagent this session
    /// starts afterwards keeps them off too, until `session_scope_on` names
    /// them. False when absent: the scopes are off until something turns them
    /// on.
    #[serde(default)]
    pub keep_off: bool,
}

/// Which session is asking, and which session it takes its scopes from.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SessionInheritParams {
    /// The calling session's key, printed in this session's first hook context.
    pub session_key: String,
    /// The session whose scopes this one takes over, as `machine/session-id`.
    /// It has to be a session this server has already seen.
    pub from_session_key: String,
}

/// Which aggregated statistics report `stats_report` computes.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestedStatsReport {
    /// Delivered tokens, events, held calls and forgettings over the last 5m, 1h, 1d and 7d, plus live contexts.
    Summary,
    /// Per-memory delivery counts by form and reason, fetches, retractions and delivered tokens.
    Memories,
    /// Per-trigger pattern fires, new activations and deny share.
    Triggers,
    /// Per-scope activations, forgettings, deliveries, tokens, tokens per delivery, memory count and live contexts.
    Scopes,
    /// Per-session delivered bytes and tokens, plus the main context's last reported size.
    Sessions,
    /// Stopped tool calls and total hook events per UTC day.
    Denies,
    /// Hook response latency percentiles (p50, p90, p99, max in microseconds) per event name.
    Latency,
    /// Delivered tokens and delivery counts per time bucket (`minute`, `hour`, `day` or `auto`).
    Series,
    /// Per-hook-event context size and answer tokens for one context; requires `session`.
    SessionSeries,
}

impl From<RequestedStatsReport> for StatsReportKind {
    fn from(report: RequestedStatsReport) -> Self {
        match report {
            RequestedStatsReport::Summary => StatsReportKind::Summary,
            RequestedStatsReport::Memories => StatsReportKind::Memories,
            RequestedStatsReport::Triggers => StatsReportKind::Triggers,
            RequestedStatsReport::Scopes => StatsReportKind::Scopes,
            RequestedStatsReport::Sessions => StatsReportKind::Sessions,
            RequestedStatsReport::Denies => StatsReportKind::Denies,
            RequestedStatsReport::Latency => StatsReportKind::Latency,
            RequestedStatsReport::Series => StatsReportKind::Series,
            RequestedStatsReport::SessionSeries => StatsReportKind::SessionSeries,
        }
    }
}

/// Time bucket size for the `series` statistics report.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestedBucket {
    /// Choose the coarsest bucket that yields a readable number of points.
    Auto,
    /// One-minute buckets.
    Minute,
    /// One-hour buckets.
    Hour,
    /// One-day buckets.
    Day,
}

impl From<RequestedBucket> for Option<Bucket> {
    fn from(bucket: RequestedBucket) -> Self {
        match bucket {
            RequestedBucket::Auto => None,
            RequestedBucket::Minute => Some(Bucket::Minute),
            RequestedBucket::Hour => Some(Bucket::Hour),
            RequestedBucket::Day => Some(Bucket::Day),
        }
    }
}

/// Parameters for `stats_report`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatsReportParams {
    /// Which aggregated report to compute.
    pub report: RequestedStatsReport,
    /// Only rows at or after this time, in ISO 8601 with an offset, such as
    /// `2026-10-04T12:00:00Z`.
    #[serde(default)]
    pub from: Option<String>,
    /// Only rows at or before this time, in the same form as `from`.
    #[serde(default)]
    pub to: Option<String>,
    /// Restrict to one session (`machine/session-id`), or one context
    /// (`machine/session-id/agent-id`) for `session_series`. Required when
    /// `report` is `session_series`.
    #[serde(default)]
    pub session: Option<String>,
    /// Restrict to one scope id where applicable (`memories`, `triggers`,
    /// `scopes`, `sessions`, `summary`, `series`).
    #[serde(default)]
    pub scope: Option<String>,
    /// Whether a session's subagents count towards it; true when absent.
    #[serde(default)]
    pub include_subagents: Option<bool>,
    /// Time bucket size when `report` is `series`; `auto` when absent.
    #[serde(default)]
    pub bucket: Option<RequestedBucket>,
}

/// Which raw statistics log table `stats_log` reads.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RequestedLogTable {
    /// Every hook event answered by the server, with decision, latency and answer size.
    HookEvents,
    /// Every trigger match recorded during a hook event.
    TriggerFires,
    /// Every memory delivery, retraction or shrink recorded during a hook event.
    Deliveries,
    /// Every recorded MCP tool call.
    ToolCalls,
}

impl From<RequestedLogTable> for LogTable {
    fn from(table: RequestedLogTable) -> Self {
        match table {
            RequestedLogTable::HookEvents => LogTable::HookEvents,
            RequestedLogTable::TriggerFires => LogTable::TriggerFires,
            RequestedLogTable::Deliveries => LogTable::Deliveries,
            RequestedLogTable::ToolCalls => LogTable::ToolCalls,
        }
    }
}

/// Parameters for `stats_log`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct StatsLogParams {
    /// Which raw log table to read.
    pub table: RequestedLogTable,
    /// Only rows at or after this time, in ISO 8601 with an offset, such as
    /// `2026-10-04T12:00:00Z`.
    #[serde(default)]
    pub from: Option<String>,
    /// Only rows at or before this time, in the same form as `from`.
    #[serde(default)]
    pub to: Option<String>,
    /// Only rows for this session (`machine/session-id`, with subagents unless
    /// `include_subagents` is false) or this specific subagent
    /// (`machine/session-id/agent-id`).
    #[serde(default)]
    pub session: Option<String>,
    /// Only rows for this scope id (applies to `trigger_fires`, `deliveries`
    /// and `tool_calls`).
    #[serde(default)]
    pub scope: Option<String>,
    /// Only rows for this memory id (applies to `deliveries` and `tool_calls`).
    #[serde(default)]
    pub memory: Option<String>,
    /// Whether a session's subagents are included when `session` is absent or
    /// names a main session; true when absent.
    #[serde(default)]
    pub include_subagents: Option<bool>,
    /// `newest` first (default) or `oldest` first.
    #[serde(default)]
    pub order: Option<RequestedOrder>,
    /// Rows per page, at most 200; 50 when absent.
    #[serde(default)]
    pub limit: Option<u32>,
    /// Only rows with an id strictly below this cursor: the `next` returned by
    /// a `newest`-first page.
    #[serde(default)]
    pub before: Option<i64>,
    /// Only rows with an id strictly above this cursor: the `next` returned by
    /// an `oldest`-first page.
    #[serde(default)]
    pub after: Option<i64>,
}

/// The context a `session_key` names.
///
/// MCP tool calls carry no session identity, so the key is a parameter and can
/// be anything the model wrote. A key that names no context is refused as an
/// invalid parameter rather than silently creating a context of its own, which
/// would collect deliveries no session ever sees.
pub fn parse_session_key(session_key: &str) -> Result<ContextKey, ErrorData> {
    ContextKey::parse(session_key).map_err(|error| {
        ErrorData::invalid_params(format!("session_key must name a context: {error}"), None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detects a session key split that drops the agent, which would let a
    /// subagent's calls change its parent session's scopes.
    #[test]
    fn a_session_key_with_three_parts_names_a_subagent() {
        let key = parse_session_key("alpha/session-1/agent-7").expect("three parts are a key");
        assert_eq!(key, ContextKey::subagent("alpha", "session-1", "agent-7"));
        let main = parse_session_key("alpha/session-1").expect("two parts are a key");
        assert_eq!(main, ContextKey::main("alpha", "session-1"));
    }

    /// Detects a key accepted with a part missing: `alpha/` would name the
    /// session with the empty id, a context no session ever reads.
    #[test]
    fn a_session_key_with_a_missing_or_extra_part_is_refused() {
        for key in [
            "",
            "alpha",
            "alpha/",
            "/session-1",
            "alpha//agent",
            "a/b/c/d",
        ] {
            assert!(
                parse_session_key(key).is_err(),
                "`{key}` names no context and must be refused"
            );
        }
    }
}
