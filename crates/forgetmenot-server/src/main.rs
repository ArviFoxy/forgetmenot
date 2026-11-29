//! The `forgetmenot` command.

use std::collections::BTreeSet;
use std::io::{self, BufWriter, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use clap::{Args, Parser, Subcommand, ValueEnum};
use forgetmenot_server::clock::SystemClock;
use forgetmenot_server::config::{Config, DEFAULT_SNAPSHOT_DEBOUNCE_MS};
use forgetmenot_server::context::ContextKey;
use forgetmenot_server::stats::activations::{ActivationExportFilter, EXPORT_BATCH_SIZE};
use forgetmenot_server::stats::{
    DenyDayRow, Filter, LatencyRow, MemoryStatsRow, SessionStatsRow, StatsReader, TriggerStatsRow,
    Window, format_bytes, tokens_of,
};
use forgetmenot_server::store::catalog::Catalog;
use forgetmenot_server::store::git::GitRepo;
use forgetmenot_server::store::migrate::{self, FormatStatus};
use forgetmenot_server::store::settings::{DEFAULT_CHARACTERS_PER_TOKEN, SETTINGS_PATH};
use forgetmenot_server::store::validate::validate;
use serde::Serialize;

#[derive(Parser)]
#[command(
    name = "forgetmenot",
    version,
    about = "Trigger-based, scoped memory for Claude Code"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server.
    Serve(ServeArgs),
    /// Report every problem in a store, and its counts when there are none.
    Check {
        /// Directory of the store's git repository.
        #[arg(long, value_name = "PATH")]
        store: PathBuf,
    },
    /// Migrate a store repository to the current format version.
    Migrate {
        /// Directory of the store's git repository.
        #[arg(long, value_name = "PATH")]
        store: PathBuf,
    },
    /// Report what the statistics log holds: what was shown for each memory,
    /// what each trigger and scope did, stopped calls per day, hook latency and
    /// delivered bytes per session, each session counting its subagents.
    Stats(StatsArgs),
    /// Stream rows from the statistics database as newline-delimited JSON
    /// (NDJSON) to stdout.
    Export(ExportArgs),
}

/// Where the server listens and what it reads and writes.
#[derive(Args)]
struct ServeArgs {
    /// Directory of the store's git repository; created if it does not exist.
    #[arg(long, value_name = "PATH")]
    store: PathBuf,
    /// Address to listen on.
    #[arg(long, value_name = "ADDR")]
    listen: Option<SocketAddr>,
    /// File the live contexts are snapshotted to.
    #[arg(long, value_name = "PATH")]
    state_path: Option<PathBuf>,
    /// The sqlite database statistics are appended to.
    #[arg(long, value_name = "PATH")]
    stats_path: Option<PathBuf>,
    /// Directory of the built frontend to serve at `/`.
    #[arg(long, value_name = "PATH")]
    web_dist: Option<PathBuf>,
    /// A Host header value accepted on `/mcp`; may be given more than once.
    #[arg(long = "allowed-host", value_name = "HOST")]
    allowed_hosts: Vec<String>,
    /// How long a context change waits for further changes before the state
    /// file is written.
    #[arg(long, value_name = "MS", default_value_t = DEFAULT_SNAPSHOT_DEBOUNCE_MS)]
    snapshot_debounce_ms: u64,
    /// Drop contexts not seen for this many days; they are kept forever without
    /// it.
    #[arg(long, value_name = "DAYS")]
    context_retention_days: Option<u64>,
    /// Delete transaction branches not written to for this many days; they are
    /// kept forever without it.
    #[arg(long, value_name = "DAYS")]
    branch_retention_days: Option<u64>,
    /// Record nothing in the scope activation log, which otherwise records
    /// every scope that comes on in a session with the full text of the message
    /// that turned it on. What is already recorded is kept.
    #[arg(long)]
    no_activation_log: bool,
    /// Delete scope activation log entries older than this many days, and the
    /// message texts no remaining entry names; they are kept forever without
    /// it.
    #[arg(long, value_name = "DAYS")]
    activation_log_retention_days: Option<u64>,
}

impl ServeArgs {
    fn into_config(self) -> Config {
        let mut config = Config::new(&self.store);
        if let Some(listen) = self.listen {
            config.listen = listen;
        }
        if let Some(state_path) = self.state_path {
            config.state_path = state_path;
        }
        if let Some(stats_path) = self.stats_path {
            config.stats_path = stats_path;
        }
        config.web_dist = self.web_dist;
        config.allowed_hosts = self.allowed_hosts;
        config.snapshot_debounce_ms = self.snapshot_debounce_ms;
        config.context_retention_days = self.context_retention_days;
        config.branch_retention_days = self.branch_retention_days;
        config.activation_log = !self.no_activation_log;
        config.activation_log_retention_days = self.activation_log_retention_days;
        config
    }
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Check { store } => check(&store),
        Command::Migrate { store } => migrate_store(&store),
        Command::Serve(arguments) => serve(arguments.into_config()),
        Command::Stats(arguments) => stats(&arguments),
        Command::Export(arguments) => export(&arguments),
    }
}

/// Run the server until the process is asked to stop.
fn serve(config: Config) -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("the async runtime could not be started: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async move {
        let server = match forgetmenot_server::app::start(config, Arc::new(SystemClock)).await {
            Ok(server) => server,
            Err(error) => {
                eprintln!("the server could not start: {error}");
                return ExitCode::FAILURE;
            }
        };
        tracing::info!("listening on {}", server.address);
        match server.run_until_signalled().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("the server stopped with an error: {error}");
                ExitCode::FAILURE
            }
        }
    })
}

/// Validate a store: one line per problem, else the counts.
///
/// Exit 1 on any problem, so that a commit hook or a deployment step can gate
/// on the store being valid.
fn check(store_path: &Path) -> ExitCode {
    if !store_path.exists() {
        eprintln!("{}: no such directory", store_path.display());
        return ExitCode::FAILURE;
    }
    // Opened read-only: `check` reports on a store, it does not create one.
    let repository = match GitRepo::open(store_path) {
        Ok(repository) => repository,
        Err(error) => {
            eprintln!("{}: {error}", store_path.display());
            return ExitCode::FAILURE;
        }
    };
    let mut needs_migration = false;
    match migrate::inspect(&repository) {
        Ok(FormatStatus::Current(_)) => {}
        Ok(FormatStatus::NeedsMigration { found, current }) => {
            println!(
                "{SETTINGS_PATH}: store format_version is {found}, expected {current}; \
                 run `forgetmenot migrate --store {}`",
                store_path.display()
            );
            needs_migration = true;
        }
        Err(error) => {
            println!("{SETTINGS_PATH}: {error}");
            return ExitCode::FAILURE;
        }
    }
    let catalog = match Catalog::load(&repository) {
        Ok(catalog) => catalog,
        Err(error) => {
            eprintln!("{}: {error}", store_path.display());
            return ExitCode::FAILURE;
        }
    };

    let report = validate(&catalog);
    // Warnings are printed whatever the outcome: a skipped file or a memory with
    // no index entry is worth seeing, but neither makes the store invalid.
    for warning in report.warnings() {
        println!("{}: warning: {warning}", warning.path());
    }
    if report.has_errors() || needs_migration {
        for error in report.errors() {
            println!("{}: {error}", error.path());
        }
        return ExitCode::FAILURE;
    }

    println!("scopes: {}", catalog.scopes().len());
    println!("memories: {}", catalog.memories().len());
    println!("triggers: {}", catalog.triggers().len());
    ExitCode::SUCCESS
}

/// Upgrade a store repository to the current format version in one commit.
fn migrate_store(store_path: &Path) -> ExitCode {
    if !store_path.exists() {
        eprintln!("{}: no such directory", store_path.display());
        return ExitCode::FAILURE;
    }
    let repository = match GitRepo::open(store_path) {
        Ok(repository) => repository,
        Err(error) => {
            eprintln!("{}: {error}", store_path.display());
            return ExitCode::FAILURE;
        }
    };
    match migrate::to_current(&repository) {
        Ok(None) => {
            println!(
                "store is already at format_version {}",
                migrate::CURRENT_VERSION
            );
            ExitCode::SUCCESS
        }
        Ok(Some(report)) => {
            println!(
                "migrated store from v{} to v{} (commit {})",
                report.from_version, report.to_version, report.commit_oid
            );
            for (title, summary) in report.applied_steps {
                println!("  - {title}: {summary}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{}: {error}", store_path.display());
            ExitCode::FAILURE
        }
    }
}

/// What to report and in which form.
#[derive(Args)]
struct StatsArgs {
    /// The sqlite database the server appended statistics to.
    #[arg(long, value_name = "PATH")]
    stats_path: PathBuf,
    /// Print one JSON object holding every aggregate instead of tables, with
    /// raw character counts rather than tokens.
    #[arg(long)]
    json: bool,
}

/// Every aggregate, as one JSON object.
///
/// There is no live-context count here, and the scopes are the ones the log
/// names rather than the ones the store has: which contexts are working in a
/// scope right now and which scopes exist are state a running server holds, and
/// this command reads a file. The figures are the raw character counts the log
/// holds; the tables below turn them into tokens.
///
/// The sessions are one row per main context, each carrying what its subagents
/// were delivered as well as its own, which is what [`Filter::all`] counts.
#[derive(Serialize)]
struct StatsReport {
    memories: Vec<MemoryStatsRow>,
    triggers: Vec<TriggerStatsRow>,
    scopes: Vec<ScopeActivationsRow>,
    denies: Vec<DenyDayRow>,
    latency: Vec<LatencyRow>,
    sessions: Vec<SessionStatsRow>,
}

/// What one scope did, as a file can answer it.
#[derive(Serialize)]
struct ScopeActivationsRow {
    scope_id: String,
    activations: u64,
    forgettings: u64,
    chars: u64,
    deliveries: u64,
}

/// Report the statistics at `--stats-path`.
fn stats(arguments: &StatsArgs) -> ExitCode {
    let reader = match StatsReader::open(&arguments.stats_path) {
        Ok(reader) => reader,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    // No active scope sets and no scope index: see StatsReport.
    let report = (|| {
        Ok::<_, forgetmenot_server::stats::StatsError>(StatsReport {
            memories: reader.memory_stats(&Filter::all())?,
            triggers: reader.trigger_stats(&Filter::all())?,
            scopes: reader
                .scope_stats(&Filter::all(), &[], &BTreeSet::new())?
                .into_iter()
                .map(|row| ScopeActivationsRow {
                    scope_id: row.scope_id,
                    activations: row.activations,
                    forgettings: row.forgettings,
                    chars: row.chars,
                    deliveries: row.deliveries,
                })
                .collect(),
            denies: reader.deny_days()?,
            latency: reader.latency()?,
            sessions: reader.session_stats(&Filter::all())?,
        })
    })();
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };

    if arguments.json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(error) => {
                eprintln!("the report could not be written as JSON: {error}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }
    print_report(&report);
    ExitCode::SUCCESS
}

/// The report as plain tables, one per aggregate.
///
/// The token figures go through the same [`tokens_of`] the server's routes use.
/// This command reads a file and not a store, so it divides by the documented
/// default rather than by a store's own setting; `--json` prints the raw
/// character counts the log holds.
fn print_report(report: &StatsReport) {
    let tokens = |chars: u64| tokens_of(chars, DEFAULT_CHARACTERS_PER_TOKEN).to_string();
    print_table(
        "memories",
        &[
            "memory",
            "shown_index",
            "shown_full_new",
            "shown_full_changed",
            "shown_full_stale",
            "fetched_full",
            "shrunk",
            "retracted",
            "tokens",
            "last_shown",
        ],
        report
            .memories
            .iter()
            .map(|row| {
                vec![
                    row.memory.clone(),
                    row.shown_index.to_string(),
                    row.shown_full_new.to_string(),
                    row.shown_full_changed.to_string(),
                    row.shown_full_stale.to_string(),
                    row.fetched_full.to_string(),
                    row.shrunk.to_string(),
                    row.retracted.to_string(),
                    tokens(row.chars),
                    row.last_shown.clone().unwrap_or_default(),
                ]
            })
            .collect(),
    );
    print_table(
        "triggers",
        &[
            "scope_id",
            "field",
            "pattern",
            "fires",
            "new_activations",
            "deny_share",
        ],
        report
            .triggers
            .iter()
            .map(|row| {
                vec![
                    row.scope_id.clone(),
                    row.field.clone(),
                    row.pattern.clone(),
                    row.fires.to_string(),
                    row.new_activations.to_string(),
                    format!("{:.2}", row.deny_share),
                ]
            })
            .collect(),
    );
    print_table(
        "scopes",
        &[
            "scope_id",
            "activations",
            "forgettings",
            "tokens",
            "deliveries",
        ],
        report
            .scopes
            .iter()
            .map(|row| {
                vec![
                    row.scope_id.clone(),
                    row.activations.to_string(),
                    row.forgettings.to_string(),
                    tokens(row.chars),
                    row.deliveries.to_string(),
                ]
            })
            .collect(),
    );
    print_table(
        "denies",
        &["day", "denies", "events"],
        report
            .denies
            .iter()
            .map(|row| {
                vec![
                    row.day.clone(),
                    row.denies.to_string(),
                    row.events.to_string(),
                ]
            })
            .collect(),
    );
    print_table(
        "latency",
        &["event", "count", "p50_us", "p90_us", "p99_us", "max_us"],
        report
            .latency
            .iter()
            .map(|row| {
                vec![
                    row.event.clone(),
                    row.count.to_string(),
                    row.p50_us.to_string(),
                    row.p90_us.to_string(),
                    row.p99_us.to_string(),
                    row.max_us.to_string(),
                ]
            })
            .collect(),
    );
    print_table(
        "sessions (each row a main context, its subagents counted with it)",
        &[
            "session_key",
            "bytes_full",
            "bytes_index",
            "tokens",
            "last_context_tokens",
        ],
        report
            .sessions
            .iter()
            .map(|row| {
                vec![
                    row.session_key.clone(),
                    format_bytes(row.bytes_full),
                    format_bytes(row.bytes_index),
                    tokens(row.chars),
                    row.last_context_tokens
                        .map(|tokens| tokens.to_string())
                        .unwrap_or_default(),
                ]
            })
            .collect(),
    );
}

/// One table: the name of the aggregate, the column names, then the rows, each
/// column as wide as its widest cell.
fn print_table(name: &str, headers: &[&str], rows: Vec<Vec<String>>) {
    println!("{name}");
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|header| header.chars().count())
        .collect();
    for row in &rows {
        for (column, cell) in row.iter().enumerate() {
            let width = cell.chars().count();
            if width > widths[column] {
                widths[column] = width;
            }
        }
    }
    println!("  {}", pad(headers.iter().copied(), &widths));
    for row in &rows {
        println!("  {}", pad(row.iter().map(String::as_str), &widths));
    }
    println!();
}

/// One line of a table: each cell padded to its column's width.
fn pad<'a>(cells: impl Iterator<Item = &'a str>, widths: &[usize]) -> String {
    cells
        .enumerate()
        .map(|(column, cell)| format!("{cell:<width$}", width = widths[column]))
        .collect::<Vec<_>>()
        .join("  ")
        .trim_end()
        .to_string()
}

/// Which log table `forgetmenot export` streams.
#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "snake_case")]
enum ExportTable {
    Activations,
    HookEvents,
    TriggerFires,
    Deliveries,
    ToolCalls,
}

/// Arguments for `forgetmenot export`.
#[derive(Args)]
struct ExportArgs {
    /// The sqlite database the server appended statistics to.
    #[arg(long, value_name = "PATH")]
    stats_path: PathBuf,
    /// Which log table to stream as NDJSON.
    #[arg(long, value_enum, default_value_t = ExportTable::Activations)]
    table: ExportTable,
    /// Only rows at or after this RFC 3339 time.
    #[arg(long, value_name = "TIME")]
    from: Option<String>,
    /// Only rows at or before this RFC 3339 time.
    #[arg(long, value_name = "TIME")]
    to: Option<String>,
    /// Only rows for this context (`machine/session-id` or `machine/session-id/agent-id`).
    #[arg(long, value_name = "KEY")]
    session: Option<String>,
    /// Only rows for this scope id.
    #[arg(long, value_name = "SCOPE")]
    scope: Option<String>,
    /// Only rows for this memory id (applies to `deliveries` and `tool_calls`).
    #[arg(long, value_name = "MEMORY")]
    memory: Option<String>,
    /// Exclude subagent rows when filtering a session or exporting all sessions.
    #[arg(long)]
    exclude_subagents: bool,
    /// Include the full matched message text on activation entries (`activations` only).
    #[arg(long)]
    include_messages: bool,
}

fn parse_rfc3339(name: &str, text: Option<&str>) -> Result<Option<DateTime<Utc>>, String> {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(text)
        .map(|instant| Some(instant.with_timezone(&Utc)))
        .map_err(|error| format!("--{name} is not an RFC 3339 time: {error}"))
}

fn write_ndjson_batches<T, Fetch>(
    mut out: impl Write,
    mut fetch: Fetch,
    id_of: impl Fn(&T) -> i64,
) -> Result<(), String>
where
    T: Serialize,
    Fetch: FnMut(Option<i64>) -> Result<Vec<T>, forgetmenot_server::stats::StatsError>,
{
    let mut after_id: Option<i64> = None;
    loop {
        let batch = fetch(after_id).map_err(|error| error.to_string())?;
        if batch.is_empty() {
            break;
        }
        after_id = batch.last().map(&id_of);
        for row in &batch {
            if let Err(error) = serde_json::to_writer(&mut out, row)
                .map_err(io::Error::from)
                .and_then(|()| out.write_all(b"\n"))
            {
                if error.kind() == io::ErrorKind::BrokenPipe {
                    return Ok(());
                }
                return Err(format!("failed to write NDJSON output: {error}"));
            }
        }
        if batch.len() < EXPORT_BATCH_SIZE {
            break;
        }
    }
    if let Err(error) = out.flush()
        && error.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(format!("failed to flush NDJSON output: {error}"));
    }
    Ok(())
}

/// Stream rows from `--stats-path` to stdout as NDJSON in bounded keyset batches.
fn export(arguments: &ExportArgs) -> ExitCode {
    let from = match parse_rfc3339("from", arguments.from.as_deref()) {
        Ok(from) => from,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let to = match parse_rfc3339("to", arguments.to.as_deref()) {
        Ok(to) => to,
        Err(message) => {
            eprintln!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let session = match arguments
        .session
        .as_deref()
        .filter(|key| !key.is_empty())
        .map(ContextKey::parse)
        .transpose()
    {
        Ok(session) => session,
        Err(error) => {
            eprintln!("--session is invalid: {error}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StatsReader::open(&arguments.stats_path) {
        Ok(reader) => reader,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };

    let window = Window { from, to };
    let include_subagents = !arguments.exclude_subagents;
    let scope = arguments
        .scope
        .as_deref()
        .filter(|scope| !scope.is_empty())
        .map(str::to_string);
    let memory = arguments
        .memory
        .as_deref()
        .filter(|memory| !memory.is_empty());
    let filter = Filter {
        window,
        session: session.clone(),
        scope: scope.clone(),
        include_subagents,
    };

    let stdout = io::stdout();
    let writer = BufWriter::new(stdout.lock());
    let result = match arguments.table {
        ExportTable::Activations => {
            let export_filter = ActivationExportFilter {
                context: session,
                include_subagents,
                scope,
                window,
                include_messages: arguments.include_messages,
            };
            write_ndjson_batches(
                writer,
                |after_id| reader.activations_batch(&export_filter, after_id, EXPORT_BATCH_SIZE),
                |row| row.entry.id,
            )
        }
        ExportTable::HookEvents => write_ndjson_batches(
            writer,
            |after_id| reader.hook_events_batch(&filter, after_id, EXPORT_BATCH_SIZE),
            |row| row.id,
        ),
        ExportTable::TriggerFires => write_ndjson_batches(
            writer,
            |after_id| reader.trigger_fires_batch(&filter, after_id, EXPORT_BATCH_SIZE),
            |row| row.id,
        ),
        ExportTable::Deliveries => write_ndjson_batches(
            writer,
            |after_id| reader.deliveries_batch(&filter, memory, after_id, EXPORT_BATCH_SIZE),
            |row| row.id,
        ),
        ExportTable::ToolCalls => write_ndjson_batches(
            writer,
            |after_id| reader.tool_calls_batch(&filter, memory, after_id, EXPORT_BATCH_SIZE),
            |row| row.id,
        ),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
