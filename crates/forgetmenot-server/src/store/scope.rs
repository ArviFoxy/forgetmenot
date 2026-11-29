//! Scope files: what a scope implies and which regexes turn it on.

use serde::{Deserialize, Serialize};

use super::ScopeId;
use super::frontmatter::FrontmatterError;

/// The string a trigger regex is matched against.
///
/// [`TriggerField::Any`] is not one of those strings: it stands for all of them
/// at once, and is what a trigger means when its file does not say which field
/// it is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerField {
    /// What the user typed.
    UserMessage,
    AssistantMessage,
    /// What another agent wrote to this context: a subagent's report handed
    /// back to its session, and the task a subagent was given.
    AgentMessage,
    ToolName,
    ToolInput,
    ToolResult,
    /// The working directory of the session's shell: where `claude` was
    /// started, and after the agent runs `cd`, wherever it went.
    ShellDirectory,
    /// The directory `claude` was started in, remembered from the context's
    /// first event and never moved by a later one.
    SessionDirectory,
    Any,
}

impl TriggerField {
    /// Every text a trigger is matched against, in declaration order. `Any` is
    /// not among them, because it is every one of them rather than a text of
    /// its own.
    pub const ALL: [TriggerField; 8] = [
        TriggerField::UserMessage,
        TriggerField::AssistantMessage,
        TriggerField::AgentMessage,
        TriggerField::ToolName,
        TriggerField::ToolInput,
        TriggerField::ToolResult,
        TriggerField::ShellDirectory,
        TriggerField::SessionDirectory,
    ];

    /// The number of texts a trigger is matched against.
    pub const COUNT: usize = TriggerField::ALL.len();

    /// This field's position in [`TriggerField::ALL`], used to index the
    /// per-field regex sets, or `None` for `Any`, which has no position of its
    /// own because it belongs in every one of them.
    pub fn index(self) -> Option<usize> {
        TriggerField::ALL.iter().position(|field| *field == self)
    }

    /// The name used in scope files and in the API.
    pub fn as_str(self) -> &'static str {
        match self {
            TriggerField::UserMessage => "user_message",
            TriggerField::AssistantMessage => "assistant_message",
            TriggerField::AgentMessage => "agent_message",
            TriggerField::ToolName => "tool_name",
            TriggerField::ToolInput => "tool_input",
            TriggerField::ToolResult => "tool_result",
            TriggerField::ShellDirectory => "shell_directory",
            TriggerField::SessionDirectory => "session_directory",
            TriggerField::Any => "any",
        }
    }
}

impl std::fmt::Display for TriggerField {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Why a trigger's `on` selector is invalid.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TriggerOnProblem {
    #[error("`on` list is empty; omit `on` for every text or name at least one field")]
    EmptyList,
    #[error(
        "`any` cannot be combined with other fields in an `on` list; use `on: any` or omit `on`"
    )]
    AnyInList,
    #[error("`on` list names `{field}` more than once")]
    DuplicateField { field: TriggerField },
}

/// Which text or texts a trigger's pattern is matched against.
///
/// A single field serializes as a scalar (`on: user_message`) and multiple
/// fields serialize as a list (`on: [user_message, agent_message]`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TriggerOn {
    One(TriggerField),
    Many(Vec<TriggerField>),
}

impl TriggerOn {
    /// Check that this selector obeys the store's rules: a list must be
    /// non-empty, must not contain `any`, and must not name a field twice.
    pub fn validate(&self) -> Result<(), TriggerOnProblem> {
        let TriggerOn::Many(fields) = self else {
            return Ok(());
        };
        if fields.is_empty() {
            return Err(TriggerOnProblem::EmptyList);
        }
        let mut seen = [false; TriggerField::COUNT];
        for field in fields {
            let Some(position) = field.index() else {
                return Err(TriggerOnProblem::AnyInList);
            };
            if seen[position] {
                return Err(TriggerOnProblem::DuplicateField { field: *field });
            }
            seen[position] = true;
        }
        Ok(())
    }

    /// The concrete fields this selector targets, in order and without
    /// duplicates.
    pub fn target_fields(&self) -> Vec<TriggerField> {
        match self {
            TriggerOn::One(TriggerField::Any) => TriggerField::ALL.to_vec(),
            TriggerOn::One(field) => vec![*field],
            TriggerOn::Many(fields) => {
                let mut seen = [false; TriggerField::COUNT];
                let mut targets = Vec::with_capacity(fields.len());
                for field in fields {
                    let Some(position) = field.index() else {
                        continue;
                    };
                    if !seen[position] {
                        seen[position] = true;
                        targets.push(*field);
                    }
                }
                targets
            }
        }
    }
}

impl From<TriggerField> for TriggerOn {
    fn from(field: TriggerField) -> Self {
        TriggerOn::One(field)
    }
}

impl std::fmt::Display for TriggerOn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TriggerOn::One(field) => formatter.write_str(field.as_str()),
            TriggerOn::Many(fields) => {
                formatter.write_str("[")?;
                for (index, field) in fields.iter().enumerate() {
                    if index > 0 {
                        formatter.write_str(", ")?;
                    }
                    formatter.write_str(field.as_str())?;
                }
                formatter.write_str("]")
            }
        }
    }
}

/// One regex that turns its scope on.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    /// The string or strings the pattern is matched against, or absent for
    /// [`TriggerField::Any`], which is every text the hook sees.
    ///
    /// An `Option` rather than a defaulted field, so that a file that says
    /// nothing about `on` is written back saying nothing about it, and one that
    /// spells `on: any` out keeps the line its author wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<TriggerOn>,
    /// A regex in the syntax of the `regex` crate.
    pub pattern: String,
    /// Restricts the trigger to one machine: the trigger fires when the session
    /// runs on that machine and the pattern matches. A plain conjunct, so it is
    /// meaningful whatever `on` the trigger names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl Trigger {
    /// Validate this trigger's `on` selector.
    pub fn validate_on(&self) -> Result<(), TriggerOnProblem> {
        match &self.on {
            None => Ok(()),
            Some(on) => on.validate(),
        }
    }

    /// The selector this trigger matches on: `any` when the file does not say.
    pub fn selector(&self) -> TriggerOn {
        self.on.clone().unwrap_or(TriggerOn::One(TriggerField::Any))
    }

    /// The concrete fields this trigger matches against: all of
    /// [`TriggerField::ALL`] when `on` is absent or `any`.
    pub fn target_fields(&self) -> Vec<TriggerField> {
        match &self.on {
            None => TriggerField::ALL.to_vec(),
            Some(on) => on.target_fields(),
        }
    }
}

/// When a scope turns itself off in a context.
///
/// One struct, so that a further criterion is another field of it and a scope
/// that declares none carries no `forget` key at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Forget {
    /// The context tokens since the scope was last activated after which it is
    /// turned off. An activation is a trigger match, including one that fires
    /// while the scope is already active, or a `session_scope_on` call.
    pub tokens_since_trigger: u64,
}

/// A parsed scope file.
///
/// A scope is a flag identified by its id. Keys the format no longer defines,
/// such as the `type` label older stores wrote, are ignored on parse and are
/// not written back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeDocument {
    /// Must equal the file stem.
    pub id: ScopeId,
    /// A short text delivered to a context in full whenever this scope becomes
    /// active, like a pinned memory of the scope; absent when the scope
    /// delivers nothing of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Scopes that are on whenever this one is.
    #[serde(default)]
    pub implies: Vec<ScopeId>,
    #[serde(default)]
    pub triggers: Vec<Trigger>,
    /// When this scope turns itself off in a context; absent when it stays on
    /// until the agent turns it off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forget: Option<Forget>,
}

impl ScopeDocument {
    /// Parse a scope file.
    pub fn parse(bytes: &[u8]) -> Result<Self, FrontmatterError> {
        let text = std::str::from_utf8(bytes).map_err(|_| FrontmatterError::NotUtf8)?;
        Ok(yaml_serde::from_str(text)?)
    }

    /// Render the scope back to file text.
    pub fn render(&self) -> Result<String, FrontmatterError> {
        Ok(yaml_serde::to_string(self)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Detects an index derived from the enum that does not line up with
    /// `ALL`, which would route a trigger to the wrong field's regex set and
    /// fire it on the wrong text.
    #[test]
    fn every_field_indexes_its_own_position() {
        for (position, field) in TriggerField::ALL.iter().enumerate() {
            assert_eq!(
                field.index(),
                Some(position),
                "field {field} indexes the wrong slot"
            );
        }
        assert_eq!(
            TriggerField::Any.index(),
            None,
            "any is every field at once, so it must not claim one field's slot"
        );
    }

    /// Detects a rename that breaks the file format: the names in scope files
    /// are snake_case and a change to them would silently stop parsing stores
    /// people already wrote. The names are the ones the README documents.
    #[test]
    fn field_names_are_the_snake_case_names_used_in_files() {
        for (name, expected) in [
            ("user_message", TriggerField::UserMessage),
            ("assistant_message", TriggerField::AssistantMessage),
            ("agent_message", TriggerField::AgentMessage),
            ("tool_name", TriggerField::ToolName),
            ("tool_input", TriggerField::ToolInput),
            ("tool_result", TriggerField::ToolResult),
            ("shell_directory", TriggerField::ShellDirectory),
            ("session_directory", TriggerField::SessionDirectory),
        ] {
            let trigger: Trigger =
                yaml_serde::from_str(&format!("on: {name}\npattern: /x\nmachine: alpha\n"))
                    .unwrap_or_else(|error| panic!("`on: {name}` must parse, got {error}"));
            assert_eq!(
                trigger.selector(),
                TriggerOn::One(expected),
                "`on: {name}` parsed as another field"
            );
            assert_eq!(trigger.target_fields(), vec![expected]);
            assert_eq!(trigger.machine.as_deref(), Some("alpha"));
            assert!(
                yaml_serde::to_string(&trigger).unwrap().contains(name),
                "a trigger on {name} was not written back with that name"
            );
        }
    }

    /// Detects two failures of the default field. A trigger whose file says
    /// nothing about `on` must match every text the hook sees, so reading the
    /// omission as a concrete field, or refusing the file, would leave the
    /// trigger firing on a fraction of what it was written for. And rendering
    /// the omission as `on: any` would add a line to every such file the moment
    /// the scope is saved, so a write that changed a pattern would show up as a
    /// rewrite of the whole trigger.
    #[test]
    fn a_trigger_that_omits_on_means_any_and_is_written_back_without_it() {
        let text = "id: widgets\ntriggers:\n- pattern: '\\bwidgets?\\b'\n";
        let scope = ScopeDocument::parse(text.as_bytes()).expect("a trigger may omit `on`");

        assert_eq!(
            scope.triggers[0].selector(),
            TriggerOn::One(TriggerField::Any),
            "a trigger without `on` must match every text the hook sees"
        );
        assert_eq!(
            scope.triggers[0].target_fields(),
            TriggerField::ALL.to_vec(),
            "a trigger without `on` must target every concrete field"
        );

        let rendered = scope.render().expect("the scope renders");
        assert!(
            !rendered.contains("on:"),
            "an omitted `on` must not be written back, got {rendered:?}"
        );
        assert_eq!(
            ScopeDocument::parse(rendered.as_bytes()).expect("the rendered scope parses"),
            scope,
            "rendering and parsing again must give the same scope, got {rendered:?}"
        );
    }

    /// Detects a list selector failing to parse, losing its fields, or changing
    /// shape when written back.
    #[test]
    fn a_trigger_with_multiple_fields_parses_and_round_trips() {
        let text = "id: widgets\ntriggers:\n- on:\n  - user_message\n  - agent_message\n  pattern: '\\bwidgets?\\b'\n";
        let scope =
            ScopeDocument::parse(text.as_bytes()).expect("a trigger may name a list of fields");

        assert_eq!(
            scope.triggers[0].on,
            Some(TriggerOn::Many(vec![
                TriggerField::UserMessage,
                TriggerField::AgentMessage,
            ]))
        );
        assert_eq!(scope.triggers[0].validate_on(), Ok(()));
        assert_eq!(
            scope.triggers[0].target_fields(),
            vec![TriggerField::UserMessage, TriggerField::AgentMessage]
        );

        let rendered = scope.render().expect("the scope renders");
        assert_eq!(
            ScopeDocument::parse(rendered.as_bytes()).expect("the rendered scope parses"),
            scope,
            "rendering and parsing again must preserve the list selector, got {rendered:?}"
        );
    }

    /// Detects invalid `on` list selectors slipping past validation: an empty
    /// list would match nothing silently, `any` inside a list is contradictory,
    /// and duplicate fields would compile redundant patterns into one field.
    #[test]
    fn invalid_trigger_on_lists_are_rejected_by_validation() {
        assert_eq!(
            TriggerOn::Many(vec![]).validate(),
            Err(TriggerOnProblem::EmptyList)
        );
        assert_eq!(
            TriggerOn::Many(vec![TriggerField::UserMessage, TriggerField::Any]).validate(),
            Err(TriggerOnProblem::AnyInList)
        );
        assert_eq!(
            TriggerOn::Many(vec![TriggerField::ToolInput, TriggerField::ToolInput]).validate(),
            Err(TriggerOnProblem::DuplicateField {
                field: TriggerField::ToolInput,
            })
        );
        assert_eq!(TriggerOn::One(TriggerField::Any).validate(), Ok(()));
        assert_eq!(
            TriggerOn::Many(vec![TriggerField::UserMessage, TriggerField::AgentMessage]).validate(),
            Ok(())
        );
    }

    /// Detects `implies` or `triggers` being required, which would reject the
    /// common scope file that only names a scope.
    #[test]
    fn implies_and_triggers_default_to_empty() {
        let scope = ScopeDocument::parse(b"id: widgets\n").unwrap();
        assert!(scope.implies.is_empty());
        assert!(scope.triggers.is_empty());
        assert_eq!(
            scope.forget, None,
            "a scope that says nothing about forgetting keeps its scopes on"
        );
    }

    /// Detects a `forget` rule that is not read from the file, or one that is
    /// written back in another shape: the scope would keep a count the file does
    /// not declare, and a write that changed a pattern would rewrite the rule.
    /// Source: this ticket's scope file, `forget: tokens_since_trigger`.
    #[test]
    fn a_forget_rule_parses_and_is_written_back_under_the_same_keys() {
        let text = "id: broad-except\nforget:\n  tokens_since_trigger: 50000\n";
        let scope = ScopeDocument::parse(text.as_bytes()).expect("a scope may declare `forget`");

        assert_eq!(
            scope.forget.expect("the rule is read").tokens_since_trigger,
            50_000
        );

        let rendered = scope.render().expect("the scope renders");
        assert_eq!(
            ScopeDocument::parse(rendered.as_bytes()).expect("the rendered scope parses"),
            scope,
            "rendering and parsing again must give the same scope, got {rendered:?}"
        );
    }

    /// Detects a scope with no `forget` rule written back with an empty one,
    /// which would put a key into every scope file the moment it is saved.
    #[test]
    fn a_scope_without_a_forget_rule_is_written_back_without_the_key() {
        let scope = ScopeDocument::parse(b"id: widgets\n").expect("a bare scope parses");
        let rendered = scope.render().expect("the scope renders");
        assert!(
            !rendered.contains("forget"),
            "a scope that forgets nothing must carry no forget key, got {rendered:?}"
        );
    }

    /// Detects a scope's own `message` dropped on the way in or on the way out:
    /// the text a scope delivers whenever it becomes active would vanish the
    /// moment anybody saved the scope, and nothing else in the file says it was
    /// ever there. Source: issue #7, where a scope file may carry a short
    /// message.
    #[test]
    fn a_scope_message_is_read_and_written_back_under_the_same_key() {
        let text = "id: widgets\nmessage: Part numbers are never renumbered.\n";
        let scope = ScopeDocument::parse(text.as_bytes()).expect("a scope may carry a message");

        assert_eq!(
            scope.message.as_deref(),
            Some("Part numbers are never renumbered."),
            "the message must be read from the file"
        );

        let rendered = scope.render().expect("the scope renders");
        assert_eq!(
            ScopeDocument::parse(rendered.as_bytes()).expect("the rendered scope parses"),
            scope,
            "rendering and parsing again must give the same scope, got {rendered:?}"
        );
    }

    /// Detects a reader that refuses the `type` label scope files used to
    /// carry, which would make every scope of a store written before the label
    /// was dropped unreadable, and a writer that puts the label back into the
    /// file it saves. Source: the doc comment of [`ScopeDocument`], which says
    /// keys the format no longer defines are ignored and not written back.
    #[test]
    fn a_legacy_type_key_is_ignored_and_is_not_written_back() {
        let text = "id: legacy\ntype: project\nimplies:\n- rocketry\n";
        let scope =
            ScopeDocument::parse(text.as_bytes()).expect("a legacy type key must not stop a parse");

        assert_eq!(
            scope.implies,
            vec![ScopeId::new("rocketry")],
            "the keys the format defines must survive the legacy key"
        );

        let rendered = scope.render().expect("the scope renders");
        assert!(
            !rendered.contains("type"),
            "the saved file must not carry the legacy key, got {rendered:?}"
        );
    }
}
