//! What one hook event means for a context, whatever harness sent it.
//!
//! Each harness has a module that reads its own events into an [`EventPlan`]
//! and writes an [`Answer`] the way that harness reads one: [`super::claude_code`]
//! and [`super::antigravity`]. Everything between the two, the state machine of
//! [`super::handle`], knows the plan and the answer and no harness.

use std::collections::BTreeMap;

use forgetmenot_types::hook::Harness;

use crate::context::ContextKey;
use crate::render::{ANSWER_MARKER, Rendered};
use crate::store::scope::TriggerField;
use crate::store::settings::Settings;
use crate::store::{MemoryId, ScopeId};

/// What a hook event's response channel can carry in its harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventCapability {
    /// Updates state and triggers only; the answer carries no text and cannot
    /// hold a tool call.
    ObserveOnly,
    /// Can deliver rendered memories in its answer, and cannot hold a tool
    /// call.
    Deliver,
    /// Gates a tool call and may hold (deny) it when eligible pinned memories
    /// arrive. `on_allow` describes how memories are handled when the call
    /// proceeds; `on_hold` describes how they are handled when the call is
    /// held.
    Gate {
        on_allow: GateDelivery,
        on_hold: HoldDelivery,
    },
}

impl EventCapability {
    /// Whether this event may hold (deny) a tool call.
    pub fn may_hold(self) -> bool {
        matches!(self, EventCapability::Gate { .. })
    }

    /// Whether this event's answer actually delivers rendered memories given
    /// whether the call is being held.
    pub fn delivers_when(self, holding: bool) -> bool {
        match self {
            EventCapability::ObserveOnly => false,
            EventCapability::Deliver => true,
            EventCapability::Gate { on_allow, on_hold } => match holding {
                true => on_hold == HoldDelivery::InlineInReason,
                false => on_allow == GateDelivery::InlineContext,
            },
        }
    }

    /// Whether this response delivers rendered memories inline inside a deny
    /// reason rather than a separate context field.
    pub fn delivers_inline_in_reason(self, holding: bool) -> bool {
        holding
            && matches!(
                self,
                EventCapability::Gate {
                    on_hold: HoldDelivery::InlineInReason,
                    ..
                }
            )
    }
}

/// How an allowed gated event delivers owed memories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateDelivery {
    /// Deliver rendered memories inline in the allow response.
    InlineContext,
    /// Cannot attach text on allow; leave memories owed for the next
    /// delivering event.
    Defer,
}

/// How a held (denied) gated event handles owed memories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoldDelivery {
    /// Embed rendered memories directly in the deny reason so the model sees
    /// them in the single deny channel the harness surfaces.
    InlineInReason,
    /// Leave memories owed for the immediately following delivering event and
    /// emit a concise hold notice naming the scopes and pinned memories.
    DeferWithNotice,
}

/// One event, reduced to what the state machine needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventPlan {
    /// The context this event acts on. For `SubagentStart` that is the child,
    /// not the session the event arrived on.
    pub key: ContextKey,
    /// The harness the event comes from, which is what writes the answer.
    pub harness: Harness,
    /// The event's name as its harness spells it.
    pub event_name: &'static str,
    /// The texts to match triggers against, in the order they are matched.
    pub texts: Vec<(TriggerField, String)>,
    /// What this event's response channel can carry: observe only, deliver
    /// context, or gate a tool call with explicit allow/hold delivery rules.
    pub capability: EventCapability,
    /// The tool about to run, for `PreToolUse` alone, which is what the store's
    /// exemptions are matched against.
    pub tool_name: Option<String>,
    /// Whether the answer also tells the model which session key to pass to
    /// the MCP tools.
    pub session_start: bool,
    /// The directory this event reports: for Claude Code the event's own `cwd`,
    /// except for `CwdChanged`, where it is the directory the event puts in
    /// force; for Antigravity the conversation's workspace directories, one per
    /// line. A context that has not remembered a session directory yet takes
    /// this as its own.
    pub cwd: Option<String>,
    /// Whether this event matches the two directory fields. True for the
    /// events that carry a directory worth matching: the session start, every
    /// tool call, and a change of the shell's directory.
    pub matches_directories: bool,
    /// The task a subagent was given, as the client read it from the subagent's
    /// metadata file; absent outside a subagent. At `SubagentStart` it is also
    /// matched against the user-message triggers, because it is what the
    /// subagent was told to do; this field is what names the context.
    pub task: Option<String>,
    /// The first thing the user said in the session, where the event itself
    /// carries it and the client need not read it from a transcript.
    pub first_prompt: Option<String>,
    /// The kind of subagent that started, for `SubagentStart` alone. It is what
    /// names the context when nothing said what the task was.
    pub agent_type: Option<String>,
    /// The context that spawned the one this event acts on, for `SubagentStart`
    /// alone: the spawning subagent when the request named one, else the
    /// session the event arrived on. It is what the new context inherits its
    /// scopes and its session directory from. Every other event acts on a
    /// context that already exists, so it names no spawner.
    pub parent: Option<ContextKey>,
    /// Whether the context size this event reports is the parent's rather than
    /// this plan's own context's, which is true of `SubagentStart` alone.
    ///
    /// The client reads the size from the transcript of the session the event
    /// arrived on, and a `SubagentStart` arrives on the parent while it acts on
    /// the child. The child's transcript begins empty, so its own events report
    /// a size that starts near zero and has nothing to do with the number here.
    /// Everything counted in tokens is therefore left unset by such an event and
    /// counts from the first event of the child that carries the child's own
    /// size; the statistics still record the size as it arrived.
    pub tokens_are_the_parents: bool,
}

/// One pinned memory that triggered a tool-call hold, paired with its scope.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HoldTrigger {
    pub scope: ScopeId,
    pub memory: MemoryId,
}

/// What the server decided to say to one event, before a harness's module
/// writes it in that harness's own form.
#[derive(Clone, Debug)]
pub enum Answer {
    /// Nothing to deliver and no tool call held.
    None,
    /// Deliver rendered memories without holding a tool call.
    Deliver(Rendered),
    /// Hold (deny) the tool call because eligible pinned memories arrived.
    /// `rendered` is `Some` when this harness embeds delivered text in the
    /// deny channel (`HoldDelivery::InlineInReason`), and `None` when delivery
    /// is deferred (`HoldDelivery::DeferWithNotice`).
    Hold {
        triggers: Vec<HoldTrigger>,
        rendered: Option<Rendered>,
    },
}

impl Answer {
    /// The rendered memory payload delivered in this answer, if any.
    pub fn rendered(&self) -> Option<&Rendered> {
        match self {
            Answer::None => None,
            Answer::Deliver(rendered) => Some(rendered),
            Answer::Hold { rendered, .. } => rendered.as_ref(),
        }
    }
}

/// Format the triggering scopes and pinned memory ids for a hold notice,
/// grouped by scope in deterministic order.
///
/// Example: `"scope widgets (widget-naming)"` or
/// `"scopes rocketry (rocket-stages), widgets (widget-naming)"`.
pub fn format_hold_summary(triggers: &[HoldTrigger]) -> String {
    let mut by_scope: BTreeMap<&ScopeId, Vec<&MemoryId>> = BTreeMap::new();
    for trigger in triggers {
        let list = by_scope.entry(&trigger.scope).or_default();
        if !list.contains(&&trigger.memory) {
            list.push(&trigger.memory);
        }
    }
    if by_scope.is_empty() {
        return "pinned memories".to_string();
    }
    let label = if by_scope.len() == 1 {
        "scope"
    } else {
        "scopes"
    };
    let parts: Vec<String> = by_scope
        .into_iter()
        .map(|(scope, memories)| {
            let ids: Vec<&str> = memories.into_iter().map(MemoryId::as_str).collect();
            format!("{scope} ({})", ids.join(", "))
        })
        .collect();
    format!("{label} {}", parts.join(", "))
}

/// Whether `text` is this server's own answer handed back through a tool.
///
/// An answer past the store's threshold is written to a file by Claude Code,
/// which shows the model a preview and the path; the notice at the top of such
/// an answer tells the model to read that file, so the whole answer comes back
/// as the result of a `Read` — every scope id of the available list and the
/// text of every pinned memory delivered. Matched against the tool-result
/// triggers, that one result activates every scope the answer names, which is
/// the store's own traffic and not the session's work.
///
/// The mark is [`ANSWER_MARKER`], the line every answer opens with. It is
/// looked for on any line, because the notice comes before it and a `Read`
/// prints the file's lines numbered: the digits, the whitespace and the `\u{2192}`
/// or tab Claude Code puts in front of a line are stripped before comparing.
pub fn carries_own_answer(text: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start_matches(|character: char| {
            character.is_ascii_digit() || character.is_whitespace() || character == '\u{2192}'
        })
        .starts_with(ANSWER_MARKER)
    })
}

/// Whether the store lists `tool_name` among the tools whose name, input and
/// result are kept out of the texts the triggers are matched against. The
/// names are the harness's own, so a store used from two harnesses lists a
/// tool under each name it goes by.
pub fn listed_exempt(settings: &Settings, tool_name: &str) -> bool {
    settings
        .trigger_exempt_tools
        .iter()
        .any(|exempt| exempt == tool_name)
}

pub fn push_text(plan: &mut EventPlan, field: TriggerField, text: Option<&str>) {
    if let Some(text) = text.filter(|text| !text.is_empty()) {
        plan.texts.push((field, text.to_string()));
    }
}

/// Every string in a JSON value, in document order, joined by newlines and
/// truncated to `cap` bytes on a character boundary.
///
/// Object keys are left out: a trigger matches what a tool was called with or
/// what it returned, not the names of the fields carrying it.
pub fn string_leaves(value: &serde_json::Value, cap: usize) -> String {
    let mut text = String::new();
    collect_strings(value, cap, &mut text);
    text
}

fn collect_strings(value: &serde_json::Value, cap: usize, text: &mut String) {
    if text.len() >= cap {
        return;
    }
    match value {
        serde_json::Value::String(leaf) => {
            if !text.is_empty() {
                text.push('\n');
            }
            let room = cap.saturating_sub(text.len());
            if leaf.len() <= room {
                text.push_str(leaf);
            } else {
                let mut end = room;
                while end > 0 && !leaf.is_char_boundary(end) {
                    end -= 1;
                }
                text.push_str(&leaf[..end]);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_strings(item, cap, text);
            }
        }
        serde_json::Value::Object(fields) => {
            for field in fields.values() {
                collect_strings(field, cap, text);
            }
        }
        _ => {}
    }
}
