//! What a subagent is, seen from outside a single event: where its scopes come
//! from, that its delivery record is its own, and where its writes land.
//!
//! A subagent is the one context nobody starts: Claude Code opens it, the server
//! creates it from its parent, and from then on it is a context like any other,
//! with its own record, its own events and its own writes. None of that is
//! visible in one event, so all of it lives here. What one `SubagentStart`
//! contributes — that it acts on the child's key and matches the task against
//! the user-message triggers — is `hook::claude_code`'s own unit test and is not
//! asserted again.

mod common;
mod scenario;

use scenario::{Field, Store, World, read};
use serde_json::json;

/// The machine these scenarios run on, which is the machine the example store's
/// `workshop` trigger and its session memories are written for.
const ALPHA: &str = "alpha";

/// A directory no trigger of the example store fires on, so that a scenario's
/// scopes are the ones it asked for.
const NEUTRAL: &str = "/home/dev/notes";

/// The two base scopes every context (main or subagent) starts with: `global`
/// and `machine:<machine>`.
fn base_scopes_set(machine: &str) -> std::collections::BTreeSet<String> {
    ["global".to_string(), format!("machine:{machine}")]
        .into_iter()
        .collect()
}

/// The three scopes a main session (and a `session_only` subagent) starts with:
/// the store's `global`, the machine's, and the session's own.
fn implicit_scopes(machine: &str, session_id: &str) -> std::collections::BTreeSet<String> {
    [
        "global".to_string(),
        format!("machine:{machine}"),
        format!("session:{machine}/{session_id}"),
    ]
    .into_iter()
    .collect()
}

/// Detects a child created from the implicit scopes while the store asks for
/// inheritance, and a child created with a copy of its parent's delivery record.
///
/// The parent's prompt names a widget, so it works in `widgets` and in the
/// `rocketry` that `widgets` implies. The child is created from that set, so the
/// same memories are due to it; and it holds nothing yet, so everything due
/// arrives at its start, `bench-power` included, which the parent was given long
/// before the child existed. A child that copied the record would be sent none
/// of it and would act on a pinned memory it was never shown.
///
/// The scopes are read back from the server rather than inferred from the
/// deliveries: a child could be given the right texts once by matching the
/// task and still not be working in the scope afterwards.
#[test]
fn a_subagent_inherits_the_parents_scopes_and_not_its_record() {
    let world = World::new().store(Store::example()).build();
    let session = world.claude(ALPHA).session();

    session.start_in(NEUTRAL);
    session
        .prompt("rename the widget brackets")
        .assert(|answer| {
            assert!(
                answer.delivers_full("widget-naming"),
                "the prompt names a widget, so widgets comes on for the parent"
            );
        });

    let child = session.subagent("general-purpose", "list the files");

    assert!(
        child.start_answer().delivers_full("widget-naming"),
        "the child copied the scopes, so the widget rule is due to it"
    );
    assert!(
        child.start_answer().delivers_full("bench-power"),
        "the child's record is its own, so the global rule the parent already holds \
         arrives here too"
    );
    let scopes = child.active_scopes();
    assert!(
        scopes.contains("widgets") && scopes.contains("rocketry"),
        "the child works in the scopes its parent was in, implications included, got {scopes:?}"
    );
}

/// Detects `subagents_inherit_scopes` failing to separate `none` (only global
/// and machine), `session_only` (also the session scope), and `all` (all
/// parent active scopes).
#[test]
fn a_subagent_starts_with_the_scopes_selected_by_subagents_inherit_scopes() {
    // `none`: only `global` and `machine:<name>`; neither `widgets` nor the
    // session scope is active.
    let none_world = World::new()
        .store(Store::example())
        .settings(|settings| {
            settings.subagents_inherit_scopes("none");
        })
        .build();
    let none_session = none_world.claude(ALPHA).session_named("session-1");
    none_session.start_in(NEUTRAL);
    none_session
        .prompt("rename the widget brackets")
        .assert(|answer| assert!(answer.delivers_full("widget-naming")));

    let none_child = none_session.subagent("general-purpose", "list the files");
    assert!(
        none_child.start_answer().delivers_full("bench-power"),
        "the global rule is in a base scope, so it is due to the child"
    );
    assert!(
        !none_child.start_answer().delivers_full("widget-naming"),
        "with none, the parent's widgets scope is not inherited"
    );
    assert!(
        !none_child
            .start_answer()
            .delivers_index("sessions/alpha/session-1/notes"),
        "with none, the session scope is not inherited either"
    );
    assert_eq!(
        none_child.active_scopes(),
        base_scopes_set(ALPHA),
        "with none, a child starts with only global and machine scopes"
    );
    assert!(
        none_session.active_scopes().contains("widgets"),
        "what the child starts with says nothing about the parent"
    );

    // `session_only`: `global`, `machine:<name>`, and `session:<machine>/<id>`,
    // but not the parent's `widgets` scope.
    let session_only_world = World::new()
        .store(Store::example())
        .settings(|settings| {
            settings.subagents_inherit_scopes("session_only");
        })
        .build();
    let session_only_parent = session_only_world.claude(ALPHA).session_named("session-1");
    session_only_parent.start_in(NEUTRAL);
    session_only_parent
        .prompt("rename the widget brackets")
        .assert(|answer| assert!(answer.delivers_full("widget-naming")));

    let session_only_child = session_only_parent.subagent("general-purpose", "list the files");
    assert!(
        session_only_child
            .start_answer()
            .delivers_full("bench-power"),
        "the global rule is due"
    );
    assert!(
        session_only_child
            .start_answer()
            .delivers_index("sessions/alpha/session-1/notes"),
        "with session_only, the session scope IS inherited"
    );
    assert!(
        !session_only_child
            .start_answer()
            .delivers_full("widget-naming"),
        "with session_only, the parent's widgets scope is not inherited"
    );
    assert_eq!(
        session_only_child.active_scopes(),
        implicit_scopes(ALPHA, session_only_parent.session_id()),
        "with session_only, a child works in global, machine, and session scopes"
    );
}

/// Detects a subagent of a subagent created from its session rather than from
/// the agent that spawned it: an agent that turns a scope on for the work it is
/// about to hand on would hand its own subagent a context without that scope,
/// and every agent below the first would work from the session's scopes however
/// deep it sits.
///
/// The session turns `widgets` on by naming one in a prompt, and the child
/// turns `workshop` on through the tool: `workshop`'s only trigger is a
/// directory neither of them is in, so nothing but that call can have turned it
/// on. The grandchild is created from the child, so it works in both, while the
/// session's second child is created from the session and works in `widgets`
/// alone. The scopes are read back from the server because that is where the
/// answer is: `workshop` holds no memory in this store, so nothing delivered
/// would show it either way.
#[test]
fn a_subagent_of_a_subagent_starts_with_the_scopes_of_the_agent_that_spawned_it() {
    let world = World::new().store(Store::example()).build();
    let session = world.claude(ALPHA).session();

    session.start_in(NEUTRAL);
    session.prompt("rename the widget brackets");
    let child = session.subagent("general-purpose", "list the bracket files");
    child.mcp().session_scope_on(["workshop"]).expect_ok();

    let grandchild = child.subagent("general-purpose", "measure the first bracket");
    let second_child = session.subagent("general-purpose", "list the wiring files");

    let inherited = grandchild.active_scopes();
    assert!(
        inherited.contains("workshop"),
        "the grandchild starts in the scope its spawner turned on, got {inherited:?}"
    );
    assert!(
        inherited.contains("widgets"),
        "the session's scope reached the child, and the child passes on what it works in, got \
         {inherited:?}"
    );
    assert_eq!(
        world.context(&grandchild.key())["parent"],
        json!(child.key()),
        "the context a subagent inherited from is the one reported as its parent"
    );
    let from_the_session = second_child.active_scopes();
    assert!(
        from_the_session.contains("widgets") && !from_the_session.contains("workshop"),
        "a child the session spawned starts in the session's scopes and not in another \
         subagent's, got {from_the_session:?}"
    );
}

/// Detects a task that is matched into the parent's context instead of the
/// child's: the parent would end up working in scopes nobody in it asked for,
/// and would be delivered their memories for the rest of the session.
///
/// The parent is in no project scope: it started in a neutral directory and has
/// said nothing about widgets. The task names one, and a task is matched against
/// the agent-message triggers at the child's start, which this world's `widgets`
/// has, so `widget-naming` is due in the child. The parent's next prompt names no widget, and the parent's scopes
/// never moved, so it is delivered nothing.
#[test]
fn a_subagents_task_activates_scopes_at_its_start() {
    // The example's `widgets`, with the singular also matched in another agent's
    // words, which a task is.
    let store = Store::example().scope("widgets", |scope| {
        scope
            .implies(["rocketry"])
            .trigger(Field::ToolInput, r"\bwidgets?\b")
            .trigger(Field::UserMessage, r"\bwidget\b")
            .trigger(Field::AgentMessage, r"\bwidget\b");
    });
    let world = World::new().store(store).build();
    let session = world.claude(ALPHA).session();

    session.start_in(NEUTRAL);
    assert!(
        !session.active_scopes().contains("widgets"),
        "the parent starts in no project scope, got {:?}",
        session.active_scopes()
    );

    let child = session.subagent("general-purpose", "rename the widget brackets");

    assert!(
        child.start_answer().delivers_full("widget-naming"),
        "the task names a widget, so the child starts working in widgets"
    );
    assert!(
        child.active_scopes().contains("widgets"),
        "the scope the task turned on is the child's, got {:?}",
        child.active_scopes()
    );

    session
        .prompt("carry on with the bench supply")
        .assert(|answer| {
            assert!(
                !answer.delivers_full("widget-naming"),
                "the child's task is not the parent's, so the parent is owed nothing new"
            );
            assert!(
                answer.delivers_nothing(),
                "the parent's scopes never moved and it holds everything they cover"
            );
        });
    assert!(
        !session.active_scopes().contains("widgets"),
        "the parent's scopes are unchanged, got {:?}",
        session.active_scopes()
    );
}

/// Detects a write whose author is recorded as the session rather than the
/// context that made it, which is the shape bug #11 took inside a subagent: the
/// parent would be treated as having seen a memory it was never shown, and would
/// act on the old version for the rest of its life.
///
/// The child writes `bench-power`, so the child is the context that holds it and
/// its next event carries nothing. Every other context meets the new version at
/// its next event: the parent as a change to a pinned memory it holds, at a
/// prompt, which carries text but stops nothing because only a `PreToolUse` can;
/// and a session that has nothing to do with either of them, the same way.
#[test]
fn a_subagents_write_reaches_its_parent_and_another_session_but_not_itself() {
    let world = World::new().store(Store::example()).build();
    let claude = world.claude(ALPHA);
    let parent = claude.session();
    let other = claude.session();

    parent.start_in(NEUTRAL);
    other.start_in(NEUTRAL);
    let child = parent.subagent("general-purpose", "check the bench supply");
    assert!(
        child.model_saw_full("bench-power"),
        "the child holds the rule before it rewrites it"
    );

    child
        .mcp()
        .memory_put("bench-power", |memory| {
            memory.pinned();
            memory.scope("global");
            memory.source("user");
            memory.description("Cut bench power at the wall and confirm the rail with the meter");
            memory.body(
                "# Cut bench power before rewiring\n\n\
                 The rule now also covers the charger bench, which feeds the same rail.\n",
            );
        })
        .expect_ok()
        .assert_post(|answer| {
            assert!(
                answer.delivers_nothing(),
                "the child's own next event is the call's PostToolUse, and it wrote this itself"
            );
        });

    child
        .tool("Grep", json!({ "pattern": "pub fn" }))
        .assert(|answer| {
            assert!(
                answer.allowed(),
                "the context that made the write holds it, so nothing is due and nothing stops"
            );
            assert!(
                answer.delivers_nothing(),
                "a session is never delivered its own write"
            );
        });

    parent
        .prompt("what does the bench supply rule say now")
        .assert(|answer| {
            assert!(
                answer.delivers_full("bench-power"),
                "the parent did not make the write, so the new version is a change to it"
            );
        });
    other
        .prompt("anything new about the bench supply")
        .assert(|answer| {
            assert!(
                answer.delivers_full("bench-power"),
                "a write in one session's subagent is in force in every session"
            );
        });
}

/// Detects a delivery record shared between a session's children: the second
/// child would be sent nothing the first was already given, and would work
/// without a rule it was never shown.
///
/// The store changes between the two starts. The second child is created after
/// it, so the version it is given at its start is the one the store now holds.
/// The first child was given the old one, and meets the change at its own next
/// event; it is a `PreToolUse` and the memory is pinned, so the call is
/// stopped and carries the new body. The parent, which was given the old version
/// at its start, meets it once in the same way, and the call it issues again
/// goes ahead with nothing.
#[test]
fn two_subagents_keep_separate_records() {
    let world = World::new().store(Store::example()).build();
    let session = world.claude(ALPHA).session();
    session.start_in(NEUTRAL);

    let first = session.subagent("general-purpose", "list the bench files");
    assert!(
        first.model_saw_full("bench-power"),
        "the first child is given the version the store holds at its start"
    );

    world.rewrite_memory(
        "bench-power",
        "# Cut bench power before rewiring\n\n\
         The rule now also covers the charger bench, which feeds the same rail.\n",
    );

    let second = session.subagent("general-purpose", "list the wiring files");
    assert!(
        second.model_saw_full("bench-power"),
        "the second child has a record of its own, so the new version arrives at its start"
    );

    first
        .tool("Grep", json!({ "pattern": "pub fn" }))
        .assert(|answer| {
            assert!(
                answer.allowed(),
                "under default interrupt_on=new_only, an edit to an already-seen memory delivers inline"
            );
            assert!(
                answer.delivers_full("bench-power"),
                "the first child receives the version the store now holds"
            );
        })
        .run();

    session
        .tool("Read", read("/home/dev/notes/README.md"))
        .assert(|answer| {
            assert!(
                answer.allowed(),
                "under default interrupt_on=new_only, the parent also receives the edit inline"
            );
            assert!(
                answer.delivers_full("bench-power"),
                "neither child's delivery is the parent's, so the parent meets the change too"
            );
        })
        .run();
    session
        .tool("Read", read("/home/dev/notes/README.md"))
        .assert(|answer| {
            assert!(answer.allowed(), "the parent meets the change once");
            assert!(answer.delivers_nothing());
        })
        .run();
}

/// The context growth after which everything already delivered is delivered
/// again, small enough that a scenario can name sizes around it by hand.
const REMINDER: u64 = 1_000;

/// The size the parent has reached by the time it spawns a child, far past
/// anything the child will report, so that a count taken from it is a count
/// that never ends.
const PARENT_TOKENS: u64 = 50_000;

/// The size the child's own events report, which is where a session's context
/// starts.
const CHILD_START: u64 = 10_000;

/// Detects a subagent whose reminder counts from the size the `SubagentStart`
/// reported: that size was read from the parent's transcript, and the child's
/// own events report a context that starts fresh and is far smaller, so the
/// growth since would be nothing for as long as the child lives and the rules it
/// was given at its start would never be repeated however far they fell behind.
///
/// The parent is at 50 000 when it spawns the child, and the child's own events
/// report 10 000 upwards. The child's count therefore starts at its own first
/// event: at 10 999 the growth is 999, one short of the threshold, and at 11 000
/// it is exactly the threshold, so everything the child was given at its start
/// arrives again, the pinned memory whole and the unpinned memories as index
/// lines. A count from the parent's 50 000 would deliver nothing at any of them.
#[test]
fn a_reminder_in_a_subagent_counts_from_the_subagents_own_size() {
    let world = World::new()
        .store(Store::example())
        .settings(|settings| {
            settings.reminder_tokens(Some(REMINDER));
        })
        .build();
    let session = world.claude(ALPHA).session();

    session.start_in(NEUTRAL);
    session.at_tokens(PARENT_TOKENS);
    let child = session.subagent("general-purpose", "check the bench supply");
    assert!(
        child.start_answer().delivers_full("bench-power"),
        "the child holds nothing yet, so the global rule arrives at its start"
    );
    assert!(
        child.start_answer().delivers_index("reading-list"),
        "an unpinned memory arrives at the child's start as its index line"
    );

    child.at_tokens(CHILD_START);
    child.prompt("start with the rail").assert(|answer| {
        assert!(
            answer.delivers_nothing(),
            "the child was given everything due at its start and nothing has changed"
        );
    });

    child.at_tokens(CHILD_START + REMINDER - 1);
    child.prompt("carry on").assert(|answer| {
        assert!(
            answer.delivers_nothing(),
            "999 tokens past the child's own first event is one short of the threshold"
        );
    });

    child.at_tokens(CHILD_START + REMINDER);
    child.prompt("and now").assert(|answer| {
        assert!(
            answer.delivers_full("bench-power"),
            "the threshold past the child's own first event, what it was given is out of reach"
        );
        assert!(
            answer.delivers_index("reading-list"),
            "a stale unpinned memory arrives again as its index line"
        );
    });
}
