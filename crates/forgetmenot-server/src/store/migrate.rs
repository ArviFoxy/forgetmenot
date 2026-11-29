//! Bringing a store repository written by an earlier build up to the format
//! this build reads.
//!
//! `config.yml` carries a server-owned integer key, `format_version`. A store
//! written before that key existed carries none, which reads as version 0. Each
//! migration step is a pure function on the repository tree (`BTreeMap<path,
//! bytes>`) taking version *k* to version *k* + 1, so domain structs
//! (`Settings`, `ScopeDocument`, `MemoryDocument`) never carry legacy aliases
//! once a migration exists.
//!
//! When `Store::open` or `forgetmenot migrate` runs on an older store, every
//! applicable step runs in sequence, `format_version` is stamped to
//! [`CURRENT_VERSION`], and every modified file lands in one atomic git commit
//! authored by `forgetmenot`. A store with `format_version > CURRENT_VERSION`
//! is refused immediately so an older binary never misreads or corrupts a newer
//! store.

use std::collections::BTreeMap;

use git2::Oid;
use yaml_serde::{Mapping, Value as Yaml};

use super::git::{GitError, GitRepo};
use super::settings::{self, FORMAT_VERSION_KEY, SETTINGS_PATH, SettingsError};

/// The store format version this build reads and writes.
pub const CURRENT_VERSION: u32 = 1;

/// The version to stamp onto a newly created `config.yml`, or `None` while the
/// current format version is still 0.
pub fn version_for_new_config() -> Option<u32> {
    (CURRENT_VERSION != 0).then_some(CURRENT_VERSION)
}

/// Author recorded on commits made by store migrations.
pub const MIGRATION_AUTHOR: &str = "forgetmenot";

/// All files in one repository tree, keyed by repository path.
pub type TreeFiles = BTreeMap<String, Vec<u8>>;

/// Pure tree transformation for one migration step.
pub type StepFn = fn(&mut TreeFiles) -> Result<(), String>;

/// One step of the migration chain: transforms a raw repository tree from
/// version `from` to version `from + 1`.
#[derive(Clone, Copy)]
pub struct Step {
    pub from: u32,
    pub title: &'static str,
    pub summary: &'static str,
    pub apply: StepFn,
}

/// The migration chain in order, each step reading the version the step before
/// it wrote.
pub const STEPS: &[Step] = &[Step {
    from: 0,
    title: "Migrate interrupt and subagent inheritance settings",
    summary: "Replace pinned_interrupt_execution with interrupt_on (true -> new_only, false -> never) and convert boolean subagents_inherit_scopes to none/all",
    apply: migrate_v0_to_v1,
}];

/// Version 0 -> 1:
/// - `pinned_interrupt_execution`: `true` -> `interrupt_on: new_only`, `false` -> `interrupt_on: never`
/// - `subagents_inherit_scopes`: `true` -> `"all"`, `false` -> `"none"`
///
/// All other keys and their relative order are preserved untouched.
fn migrate_v0_to_v1(files: &mut TreeFiles) -> Result<(), String> {
    let Some(bytes) = files.get(SETTINGS_PATH) else {
        return Ok(());
    };
    let existing = parse_config_mapping(bytes).map_err(|error| error.to_string())?;
    let pinned_key = Yaml::String("pinned_interrupt_execution".to_string());
    let interrupt_on_key = Yaml::String("interrupt_on".to_string());
    let inherit_key = Yaml::String("subagents_inherit_scopes".to_string());
    let has_interrupt_on = existing.contains_key(&interrupt_on_key);

    let mut updated = Mapping::with_capacity(existing.len());
    for (key, value) in existing {
        if key == pinned_key {
            let mapped = match value {
                Yaml::Bool(true) => "new_only",
                Yaml::Bool(false) => "never",
                other => {
                    return Err(format!(
                        "pinned_interrupt_execution must be a bool, found {}",
                        settings::describe_yaml_value(&other)
                    ));
                }
            };
            if !has_interrupt_on {
                updated.insert(interrupt_on_key.clone(), Yaml::String(mapped.to_string()));
            }
        } else if key == inherit_key {
            let mapped = match value {
                Yaml::Bool(true) => Yaml::String("all".to_string()),
                Yaml::Bool(false) => Yaml::String("none".to_string()),
                Yaml::String(ref text)
                    if matches!(text.as_str(), "none" | "session_only" | "all") =>
                {
                    value
                }
                other => {
                    return Err(format!(
                        "subagents_inherit_scopes must be a bool or one of none, session_only, all; found {}",
                        settings::describe_yaml_value(&other)
                    ));
                }
            };
            updated.insert(inherit_key.clone(), mapped);
        } else {
            updated.insert(key, value);
        }
    }

    let rendered = settings::render(&updated).map_err(|error| error.to_string())?;
    files.insert(SETTINGS_PATH.to_string(), rendered.into_bytes());
    Ok(())
}

/// Why a store migration could not inspect or upgrade a store.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error(
        "store format_version {found} is newer than this server supports ({supported}); \
         upgrade forgetmenot"
    )]
    NewerFormatVersion { found: u32, supported: u32 },
    #[error("config.yml sets `{FORMAT_VERSION_KEY}` to {found}, expected a non-negative integer")]
    InvalidFormatVersion { found: String },
    #[error("config.yml cannot be read: {0}")]
    ConfigNotReadable(#[from] SettingsError),
    #[error("migration step v{from} -> v{to} failed: {message}")]
    StepFailed { from: u32, to: u32, message: String },
    #[error("missing migration step from format_version {from} to {}", from + 1)]
    MissingStep { from: u32 },
    #[error(transparent)]
    Git(#[from] GitError),
}

/// The result of inspecting a store's format version without modifying it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormatStatus {
    /// The store is already at the supported format version (or needs no
    /// migration changes).
    Current(u32),
    /// The store is at an older format version and running migrations will
    /// update it.
    NeedsMigration { found: u32, current: u32 },
}

/// Pure result of running migration steps on an in-memory repository tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeMigration {
    pub from_version: u32,
    pub to_version: u32,
    pub applied_steps: Vec<(&'static str, &'static str)>,
    /// Files added, modified (`Some(bytes)`), or deleted (`None`).
    pub changed: Vec<(String, Option<Vec<u8>>)>,
}

/// Result of committing a store migration to a git repository.
#[derive(Clone, Debug)]
pub struct MigrationReport {
    pub from_version: u32,
    pub to_version: u32,
    pub commit_oid: Oid,
    pub applied_steps: Vec<(&'static str, &'static str)>,
}

/// Read the `format_version` from raw `config.yml` bytes.
///
/// An absent file, an empty file, or a mapping without `format_version` reads
/// as version 0.
pub fn read_format_version(config_bytes: Option<&[u8]>) -> Result<u32, MigrateError> {
    let Some(bytes) = config_bytes else {
        return Ok(0);
    };
    let mapping = parse_config_mapping(bytes)?;
    let key = Yaml::String(FORMAT_VERSION_KEY.to_string());
    let Some(value) = mapping.get(&key) else {
        return Ok(0);
    };
    parse_format_version_yaml(value)
}

/// Parse a `format_version` YAML value as a `u32`, or explain what was found.
pub(crate) fn parse_format_version_yaml(value: &Yaml) -> Result<u32, MigrateError> {
    match value {
        Yaml::Number(number) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| MigrateError::InvalidFormatVersion {
                found: number.to_string(),
            }),
        other => Err(MigrateError::InvalidFormatVersion {
            found: settings::describe_yaml_value(other).to_string(),
        }),
    }
}

/// Parse raw `config.yml` bytes into a YAML mapping.
pub fn parse_config_mapping(bytes: &[u8]) -> Result<Mapping, MigrateError> {
    let text = std::str::from_utf8(bytes).map_err(|_| SettingsError::NotUtf8)?;
    let document: Yaml = yaml_serde::from_str(text).map_err(SettingsError::Yaml)?;
    match document {
        Yaml::Null => Ok(Mapping::new()),
        Yaml::Mapping(mapping) => Ok(mapping),
        other => Err(MigrateError::ConfigNotReadable(SettingsError::NotAMapping(
            settings::describe_yaml_value(&other).to_string(),
        ))),
    }
}

/// Write `format_version: version` at the top of `config.yml`, keeping every
/// other entry in its existing order.
pub fn stamp_format_version(
    files: &mut BTreeMap<String, Vec<u8>>,
    version: u32,
) -> Result<(), MigrateError> {
    let existing = match files.get(SETTINGS_PATH) {
        Some(bytes) => parse_config_mapping(bytes)?,
        None => Mapping::new(),
    };
    let version_key = Yaml::String(FORMAT_VERSION_KEY.to_string());
    let mut updated = Mapping::with_capacity(existing.len() + 1);
    updated.insert(version_key.clone(), Yaml::Number(u64::from(version).into()));
    for (key, value) in existing {
        if key != version_key {
            updated.insert(key, value);
        }
    }
    let rendered = settings::render(&updated)?;
    files.insert(SETTINGS_PATH.to_string(), rendered.into_bytes());
    Ok(())
}

/// Run `steps` against an in-memory repository tree up to `target_version`.
///
/// Returns:
/// - `Err(NewerFormatVersion)` if the tree's `format_version` exceeds
///   `target_version`.
/// - `Ok(None)` if the tree is already at `target_version`, or if `config.yml`
///   is absent and no step changed any file (so a fresh store or imported
///   memory directory without `config.yml` does not gain an unnecessary commit).
/// - `Ok(Some(TreeMigration))` with the exact file changes to commit.
pub fn run_steps(
    files: &BTreeMap<String, Vec<u8>>,
    steps: &[Step],
    target_version: u32,
) -> Result<Option<TreeMigration>, MigrateError> {
    let has_config = files.contains_key(SETTINGS_PATH);
    let from_version = read_format_version(files.get(SETTINGS_PATH).map(Vec::as_slice))?;
    if from_version > target_version {
        return Err(MigrateError::NewerFormatVersion {
            found: from_version,
            supported: target_version,
        });
    }
    if from_version == target_version {
        return Ok(None);
    }

    let mut working = files.clone();
    let mut applied_steps = Vec::new();
    let mut version = from_version;
    while version < target_version {
        let step = steps
            .iter()
            .find(|step| step.from == version)
            .ok_or(MigrateError::MissingStep { from: version })?;
        (step.apply)(&mut working).map_err(|message| MigrateError::StepFailed {
            from: version,
            to: version + 1,
            message,
        })?;
        applied_steps.push((step.title, step.summary));
        version += 1;
    }

    // If `config.yml` did not exist and no migration step modified any file in
    // the tree, leave the store untouched rather than creating `config.yml`.
    if !has_config && working == *files {
        return Ok(None);
    }

    stamp_format_version(&mut working, target_version)?;
    let changed = diff_trees(files, &working);
    if changed.is_empty() {
        return Ok(None);
    }

    Ok(Some(TreeMigration {
        from_version,
        to_version: target_version,
        applied_steps,
        changed,
    }))
}

/// Inspect a repository's store format status against [`CURRENT_VERSION`]
/// without writing anything.
pub fn inspect(repository: &GitRepo) -> Result<FormatStatus, MigrateError> {
    inspect_with_steps(repository, STEPS, CURRENT_VERSION)
}

/// Inspect a repository's store format status against an explicit step chain.
pub fn inspect_with_steps(
    repository: &GitRepo,
    steps: &[Step],
    target_version: u32,
) -> Result<FormatStatus, MigrateError> {
    let files = read_head_tree(repository)?;
    match run_steps(&files, steps, target_version)? {
        None => Ok(FormatStatus::Current(target_version)),
        Some(migration) => Ok(FormatStatus::NeedsMigration {
            found: migration.from_version,
            current: migration.to_version,
        }),
    }
}

/// Upgrade `repository` to [`CURRENT_VERSION`], committing all changes as one
/// atomic git commit on `main`. Returns `Ok(None)` when no migration is needed.
pub fn to_current(repository: &GitRepo) -> Result<Option<MigrationReport>, MigrateError> {
    migrate_repo(repository, STEPS, CURRENT_VERSION)
}

/// Upgrade `repository` using an explicit step chain and target version.
pub fn migrate_repo(
    repository: &GitRepo,
    steps: &[Step],
    target_version: u32,
) -> Result<Option<MigrationReport>, MigrateError> {
    let head = repository.head_oid()?;
    let files = read_tree_at(repository, head)?;
    let Some(migration) = run_steps(&files, steps, target_version)? else {
        return Ok(None);
    };

    let title = format!(
        "Migrate store format from v{} to v{}",
        migration.from_version, migration.to_version
    );
    let body = format_commit_body(&migration);
    let outcome = repository.commit_files(
        MIGRATION_AUTHOR,
        &title,
        &body,
        migration.changed,
        Some(head),
    )?;

    Ok(Some(MigrationReport {
        from_version: migration.from_version,
        to_version: migration.to_version,
        commit_oid: outcome.commit_oid,
        applied_steps: migration.applied_steps,
    }))
}

fn read_head_tree(repository: &GitRepo) -> Result<BTreeMap<String, Vec<u8>>, MigrateError> {
    let head = repository.head_oid()?;
    read_tree_at(repository, head)
}

fn read_tree_at(
    repository: &GitRepo,
    head: Oid,
) -> Result<BTreeMap<String, Vec<u8>>, MigrateError> {
    let entries = repository.read_tree(head)?;
    Ok(entries
        .into_iter()
        .map(|entry| (entry.path, entry.bytes))
        .collect())
}

fn diff_trees(
    before: &BTreeMap<String, Vec<u8>>,
    after: &BTreeMap<String, Vec<u8>>,
) -> Vec<(String, Option<Vec<u8>>)> {
    let mut changed = Vec::new();
    for (path, bytes) in after {
        if before.get(path) != Some(bytes) {
            changed.push((path.clone(), Some(bytes.clone())));
        }
    }
    for path in before.keys() {
        if !after.contains_key(path) {
            changed.push((path.clone(), None));
        }
    }
    changed
}

fn format_commit_body(migration: &TreeMigration) -> String {
    let mut lines = Vec::new();
    for (title, summary) in &migration.applied_steps {
        lines.push(format!("- {title}: {summary}"));
    }
    lines.push(String::new());
    lines.push(format!("format-version: {}", migration.to_version));
    lines.push(format!("author: {MIGRATION_AUTHOR}"));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step_zero_to_one(files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
        let Some(bytes) = files.get(SETTINGS_PATH) else {
            return Ok(());
        };
        let mut mapping = parse_config_mapping(bytes).map_err(|error| error.to_string())?;
        let old_key = Yaml::String("legacy_flag".to_string());
        if let Some(value) = mapping.remove(&old_key) {
            mapping.insert(Yaml::String("modern_flag".to_string()), value);
        }
        let rendered = settings::render(&mapping).map_err(|error| error.to_string())?;
        files.insert(SETTINGS_PATH.to_string(), rendered.into_bytes());
        Ok(())
    }

    fn step_one_to_two(files: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
        if let Some(bytes) = files.get("notes.txt").cloned() {
            let mut text = String::from_utf8(bytes).map_err(|error| error.to_string())?;
            text.push_str("migrated\n");
            files.insert("notes.txt".to_string(), text.into_bytes());
        }
        Ok(())
    }

    const TEST_STEPS: &[Step] = &[
        Step {
            from: 0,
            title: "rename legacy_flag",
            summary: "replace legacy_flag with modern_flag in config.yml",
            apply: step_zero_to_one,
        },
        Step {
            from: 1,
            title: "mark notes",
            summary: "append migrated marker to notes.txt",
            apply: step_one_to_two,
        },
    ];

    /// Detects a migration chain that skips steps, drops unrelated keys, or
    /// fails to stamp `format_version` to the target version.
    #[test]
    fn run_steps_applies_chain_in_order_and_stamps_format_version() {
        let mut files = BTreeMap::new();
        files.insert(
            SETTINGS_PATH.to_string(),
            b"legacy_flag: true\nreminder_tokens: 50000\n".to_vec(),
        );
        files.insert("notes.txt".to_string(), b"hello\n".to_vec());

        let migration = run_steps(&files, TEST_STEPS, 2)
            .expect("chain succeeds")
            .expect("migration produces changes");

        assert_eq!(migration.from_version, 0);
        assert_eq!(migration.to_version, 2);
        assert_eq!(migration.applied_steps.len(), 2);

        let changed: BTreeMap<_, _> = migration.changed.into_iter().collect();
        let config_bytes = changed
            .get(SETTINGS_PATH)
            .and_then(|value| value.as_deref())
            .expect("config.yml was updated");
        assert_eq!(read_format_version(Some(config_bytes)).unwrap(), 2);
        let config_text = std::str::from_utf8(config_bytes).unwrap();
        assert!(config_text.starts_with("format_version: 2\n"));
        assert!(config_text.contains("modern_flag: true"));
        assert!(config_text.contains("reminder_tokens: 50000"));
        assert!(!config_text.contains("legacy_flag"));

        assert_eq!(
            changed.get("notes.txt").and_then(|value| value.as_deref()),
            Some(b"hello\nmigrated\n".as_slice())
        );

        // Re-running on the migrated tree must be a no-op.
        let mut migrated_tree = files.clone();
        for (path, content) in changed {
            match content {
                Some(bytes) => {
                    migrated_tree.insert(path, bytes);
                }
                None => {
                    migrated_tree.remove(&path);
                }
            }
        }
        assert!(
            run_steps(&migrated_tree, TEST_STEPS, 2)
                .expect("re-run succeeds")
                .is_none(),
            "a tree already at target_version must produce no changes"
        );
    }

    /// Detects a newer store being silently opened or downgraded by an older
    /// server build.
    #[test]
    fn run_steps_fails_fast_when_store_format_version_is_newer_than_supported() {
        let mut files = BTreeMap::new();
        files.insert(SETTINGS_PATH.to_string(), b"format_version: 5\n".to_vec());

        let error =
            run_steps(&files, TEST_STEPS, 2).expect_err("a newer format_version must be refused");
        assert!(
            matches!(
                error,
                MigrateError::NewerFormatVersion {
                    found: 5,
                    supported: 2
                }
            ),
            "expected NewerFormatVersion, got {error:?}"
        );
    }

    /// Detects a migration creating an unnecessary `config.yml` commit on a
    /// store that has no `config.yml` and no files changed by any step.
    #[test]
    fn run_steps_leaves_store_without_config_untouched_when_no_step_changes_anything() {
        let mut files = BTreeMap::new();
        files.insert("memories/hello.md".to_string(), b"plain\n".to_vec());

        let outcome = run_steps(&files, TEST_STEPS, 2).expect("chain succeeds");
        assert!(
            outcome.is_none(),
            "a store without config.yml and with no modified files must stay untouched"
        );
    }

    /// Detects a migration failing to create `config.yml` with `format_version`
    /// when a step modifies another file in a store that had no `config.yml`.
    #[test]
    fn run_steps_creates_config_with_format_version_when_a_step_modifies_other_files() {
        let mut files = BTreeMap::new();
        files.insert("notes.txt".to_string(), b"hello\n".to_vec());

        let migration = run_steps(&files, TEST_STEPS, 2)
            .expect("chain succeeds")
            .expect("modifying notes.txt must produce a migration");
        let changed: BTreeMap<_, _> = migration.changed.into_iter().collect();
        let config_bytes = changed
            .get(SETTINGS_PATH)
            .and_then(|value| value.as_deref())
            .expect("config.yml must be created to stamp format_version");
        assert_eq!(read_format_version(Some(config_bytes)).unwrap(), 2);
    }

    /// Detects an atomic git repository migration failing to commit or failing
    /// to be idempotent on a second run.
    #[test]
    fn migrate_repo_commits_atomically_and_is_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let repo = GitRepo::open_or_init(dir.path()).expect("init repo");
        repo.commit_files(
            "tester",
            "seed v0 store",
            "",
            vec![
                (
                    SETTINGS_PATH.to_string(),
                    Some(b"legacy_flag: true\nreminder_tokens: 1000\n".to_vec()),
                ),
                ("notes.txt".to_string(), Some(b"hello\n".to_vec())),
            ],
            None,
        )
        .expect("seed commit");
        let head_before = repo.head_oid().unwrap();

        assert_eq!(
            inspect_with_steps(&repo, TEST_STEPS, 2).unwrap(),
            FormatStatus::NeedsMigration {
                found: 0,
                current: 2
            }
        );

        let report = migrate_repo(&repo, TEST_STEPS, 2)
            .expect("migration succeeds")
            .expect("migration made a commit");
        assert_ne!(report.commit_oid, head_before);
        assert_eq!(report.from_version, 0);
        assert_eq!(report.to_version, 2);
        assert_eq!(
            inspect_with_steps(&repo, TEST_STEPS, 2).unwrap(),
            FormatStatus::Current(2)
        );

        // Second run must make zero commits.
        let second = migrate_repo(&repo, TEST_STEPS, 2).expect("second run succeeds");
        assert!(second.is_none());
        assert_eq!(repo.head_oid().unwrap(), report.commit_oid);
    }

    /// Detects v0 -> v1 migration mis-mapping `pinned_interrupt_execution` or
    /// `subagents_inherit_scopes`, or dropping unrelated settings keys.
    #[test]
    fn v0_to_v1_migrates_legacy_booleans_to_enums_and_stamps_format_version() {
        for (input, expected_interrupt_on, expected_inherit) in [
            (
                "pinned_interrupt_execution: true\nsubagents_inherit_scopes: false\nreminder_tokens: 50000\n",
                settings::InterruptOn::NewOnly,
                settings::SubagentInheritance::None,
            ),
            (
                "pinned_interrupt_execution: false\nsubagents_inherit_scopes: true\n",
                settings::InterruptOn::Never,
                settings::SubagentInheritance::All,
            ),
        ] {
            let mut files = BTreeMap::new();
            files.insert(SETTINGS_PATH.to_string(), input.as_bytes().to_vec());

            let migration = run_steps(&files, STEPS, CURRENT_VERSION)
                .expect("v0 -> v1 succeeds")
                .expect("produces changes");
            let changed: BTreeMap<_, _> = migration.changed.into_iter().collect();
            let config_bytes = changed
                .get(SETTINGS_PATH)
                .and_then(|value| value.as_deref())
                .expect("config.yml updated");

            let (parsed, problems) = settings::parse(config_bytes).expect("migrated config parses");
            assert_eq!(
                problems,
                Vec::new(),
                "migrated config must have zero validation problems: {problems:?}"
            );
            assert_eq!(parsed.format_version, 1);
            assert_eq!(parsed.settings.interrupt_on, expected_interrupt_on);
            assert_eq!(parsed.settings.subagents_inherit_scopes, expected_inherit);
            if input.contains("reminder_tokens") {
                assert_eq!(parsed.settings.reminder_tokens, Some(50_000));
            }
        }
    }
}
