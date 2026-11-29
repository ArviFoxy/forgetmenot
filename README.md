# forgetmenot

Trigger-based, scoped LLM memory.

forgetmenot is a memory server for LLM coding agents, for people who work on many projects across several machines. It works with Claude Code and with Antigravity, Google's command-line agent.

- **Scopes.** Every memory belongs to one scope, such as a project/topic, the global scope (always active), or a scope bound to a specific machine or conversation session. The agent is shown only the memories in currently active scopes to reduce context bloat.
- **Triggers.** Regular expressions matched against messages and tool calls activate scopes automatically, so the agent does not have to remember to. The agent can also turn scopes on and off itself.
- **Pinned memories.** A pinned memory is shown in full whenever its scope is active. Every other memory is shown as a one-line description, and the agent reads the full text via MCP when it wants it.
- **Interception.** A tool call that brings a pinned memory into scope is held until the memory has been delivered; the agent then issues the call again.
- **Reminders.** Optionally, memories are delivered again after a set number of context tokens.
- **Git.** The store is a git repository of markdown and yaml files. Multiple agents can modify the memory at the same time - each gets their own branch and conflicts are handled when the change is merged into the main memory.
- **Backwards compatible.** Memory files use Claude Code's own auto-memory format, so an existing Claude Code memory directory can be imported directly, and migrating back to vanilla memory is easy as Claude Code can read forgetmenot's memory format (losing only the extended functionality).
- **Frontend.** A web page to browse and edit memories and scopes, and to watch live sessions.
- **Statistics.** Every trigger match, every memory shown to the agent and every memory it reads is recorded, so unused memories are visible.

One server serves every machine on a network, and a subagent receives the same memories as the context that spawned it, at any depth of subagent.

## Components

| Component | What it is |
|---|---|
| `forgetmenot` | The server: hook endpoint, MCP server, JSON API, static frontend |
| `forgetmenot-hook` | A small client that Claude Code or Antigravity runs on each hook event; it forwards the event to the server and prints the answer |
| `web/` | The frontend: browse and edit memories and scopes, watch live contexts and statistics, read the text a context would be given next |
| store | A git repository of scope and memory files, the source of truth |

## Concepts

**Memory.** A markdown note with a one-line description, stored as a file in a git repository. The agent sees a memory's description and reads the full text when it wants it. A memory can be *pinned*: its full text is then placed in the agent's context whenever its scope is active. The flag says how a memory is shown and nothing else about it. A memory belongs to exactly one scope, the subject it is about; a memory two subjects need gets a scope of its own that both of them imply, so what it costs is counted once and in one place.

**Scope.** A label that groups memories: a project, a topic, a machine, a session. A memory belongs to one scope, and a session receives only the memories of the scopes that are active in it. Three scopes exist without being defined anywhere: `global` is active in every session, `machine:<name>` in every session on that machine, and `session:<machine>/<id>` in one session only, for its private notes. Every other scope is defined by a small file naming the scopes it implies and its triggers. A scope file may also carry a short `message`, which is delivered in full whenever the scope is active, the way a pinned memory of that scope is: a scope with one short note needs no memory file for it. Under `forget` a scope says when it turns itself off in a session: `tokens_since_trigger` is the number of context tokens since the scope was last activated, by a trigger match or by the agent, after which the scope is turned off there and the memories only it delivered are withdrawn. A scope with a file exists by its file, and `global` exists always. A `machine:` or `session:` scope exists once the server has seen that machine or that session, or a store file names it; naming a scope in a memory, in another scope's `implies` or in a session's active set does not by itself make that scope exist.

**Trigger.** A condition that automatically activates a scope. Today a trigger is a regular expression, optionally limited to one machine. By default it is matched against everything that flows through a session: the user's messages, the agent's replies, the tool calls it makes and their results, and its directories; a trigger that names one of those with `on` is matched against that text alone. When a trigger matches, its scope becomes active for the rest of the session and the scope's memories are delivered. The inputs and results of the store's own MCP tools, and of any tool named in `trigger_exempt_tools`, are not matched, because they carry the memory system's own scope ids, memory ids and bodies rather than anything about the work. Triggers only turn scopes on; the agent can turn a scope off with a tool call, and a scope with a `forget` rule turns itself off once the declared number of context tokens has passed since its last match.

**Session and context.** A session is one Claude Code or Antigravity conversation. A context is either the session itself or one subagent inside it; each context keeps its own record of what it has been shown. A session start begins that record afresh and keeps the scopes the session is working in; a session id seen for the first time starts with the three implicit scopes. A subagent starts with the scopes its parent had active, its parent being the context that spawned it: the session, or the subagent that spawned it, which the client reads from the subagent's metadata file and sends beside the event. A subagent's reminders and forgetting count from its own context size, starting at its first own event: the size the event that opens it reports is the parent's, read from the parent's transcript.

**Delivery.** At every hook event the server compares what is due, the memories of the active scopes, with what the context has already seen, and sends the difference: memories never shown, memories changed since they were shown, memories shown more than a configurable number of context tokens ago, and notices for memories that were deleted or whose scope was turned off. A new version whose delivered text is the old one with lines removed and nothing added is not sent again: the context has already been given every line of it, so the new version is recorded as seen and the statistics record the skip as its own outcome. The same holds for a new version of a pinned memory whose text did not change. If a tool call is about to run while a pinned memory is due that the context has not seen, the call is held, the memory is delivered, and the agent reissues the call. After a compaction or a resume, everything due arrives once, at that session start. The answer is built one section per scope, each holding that scope's pinned memories in full and then its index lines, and a memory is printed in the section of the one scope it belongs to; the length of each section and of each memory inside it is recorded as the answer is sent, so what a scope or a memory costs is the text the model was given for it and never a figure derived afterwards.

**Branch.** Several changes to the store can be made on a git branch and landed as one commit. Nothing on a branch is delivered until it lands. See [Branches](#branches).

## Harnesses

A harness is the program that runs the model, calls its tools and runs the hooks. forgetmenot supports two, and each is read in its own terms: the server has one module per harness that reads that harness's events and writes that harness's answers, and nothing of one is expressed in the other's format. The client is told which one runs it with `--harness claude-code` (the default) or `--harness antigravity`.

The two differ in what their events say and in where text can reach the model:

| | Claude Code | Antigravity |
|---|---|---|
| A session begins | `SessionStart` | `SessionStart` |
| The user sends a prompt | `UserPromptSubmit` | `PreInvocation` numbered 0. `PreInvocation` fires before every model call and numbers the calls of a turn from 0; there is no event for a prompt |
| A tool is about to run | `PreToolUse` | `PreToolUse` |
| A tool returned | `PostToolUse`, with the result | no event carries the result |
| A turn ends | `Stop`, with the model's last message | `Stop`; the client reads the last message from the transcript |
| The directory changes | `CwdChanged` | no event; every event names the conversation's workspace directories, and each is matched |
| A subagent starts | `SubagentStart`, a context of its own | no event; a conversation is one context |
| Text reaches the model | in the answer to every event | in the answer to `SessionStart` and `PreInvocation`, as a system message |
| A call held for a pinned memory | is denied, with the hold notice and rendered memories in `permissionDecisionReason` | is denied with a reason naming the scopes and memories, and the memories arrive at the model call that follows |
| The client cannot reach the server | prints nothing and exits 1, which Claude Code treats as a hook that said nothing | prints the answer that lets the event run its course, because Antigravity requires a decision for every tool call |

What an Antigravity tool call or the end of a turn makes due is therefore not sent at that event. It stays owed, and the next model call carries it, which follows a tool call at once.

Tools go by each harness's own names: `Bash` and `Read` in Claude Code, `run_command` and `read_file` in Antigravity, where every call of an MCP tool arrives as `call_mcp_tool`. The settings that name tools, `interrupt_exempt_tools` and `trigger_exempt_tools`, match those names exactly, so a store used from both harnesses lists a tool under each name. A trigger on `tool_input` matches the strings of the call's arguments whatever the tool is called.

`answer_file_threshold` and the notice it sends concern Claude Code alone, which is the harness that saves a long answer to a file.

A frontend may wrap the user's prompt before Antigravity sees it. T3 Code puts its own instructions in front of the first prompt of a thread and the user's text in `<user_request>` tags; the triggers are matched against that text alone.

## Store layout

The store is a git repository:

```
config.yml
scopes/<id>.yaml
memories/<name>.md
memories/sessions/<machine>/<session-id>/<name>.md
```

A scope file names the scopes it implies and its triggers:

```yaml
# scopes/widgets.yaml
id: widgets
message: A widget part number is never reused or renumbered once it has shipped.
implies: [rocketry]
triggers:
  - pattern: '\bwidgets?\b'
  - on: session_directory
    pattern: '/widgets(/|$)'
    machine: alpha
forget:
  tokens_since_trigger: 50000
```

`message` is optional: the text is delivered in full when the scope becomes active, again when it changes and again at the reminder interval, and a tool call is held for it like for a pinned memory the context has not seen. It is printed as the scope and the text, with no memory id to fetch it by.

A trigger with no `on` is matched against every text of the session; `on` is either one of `any`, `user_message`, `assistant_message`, `agent_message`, `tool_name`, `tool_input`, `tool_result`, `shell_directory` or `session_directory`, or a non-empty list of distinct concrete fields such as `[user_message, agent_message]`. `user_message` is what the user typed. `agent_message` is what another agent wrote to the session: the task a subagent was given, matched once when it starts, and a prompt that consists only of `<agent-message>` frames, which is how Claude Code hands a subagent's report back to its session. Both directories come from the `cwd` value Claude Code sends with every hook event. `session_directory` is the directory `claude` was started in: the `cwd` of the session's first event, remembered for the whole session and never moved. `shell_directory` is the working directory of the session's shell: the same directory at first, and after the agent runs `cd` in its shell, wherever it went. Both are matched when the session starts, before every tool call, and when the shell directory changes. `machine` restricts a trigger to one machine: the trigger fires only when the session runs on that machine and the pattern matches.

A memory file uses Claude Code's own memory format, with forgetmenot's fields inside `metadata`:

```markdown
---
name: widgets-releases
description: Releases of widgets are cut from main only, after the full test suite
metadata:
  pinned: true
  scope: widgets
  source: user
---
Cut releases from `main` only, and only after `cargo test --workspace` is green.
```

`pinned: true` marks a memory that is shown in full while its scope is active, and the key is left out otherwise. `scope` defaults to `global`; `source` records who wrote the memory, `user` or `assistant` by convention; any other value is kept. A file written when a memory could name several scopes carries a `scopes` list instead; it is read as the first entry of that list, reported by `forgetmenot check` when it names more than one, and written back as `scope` the next time anything writes the file. Any other key is preserved untouched, so an existing Claude Code memory directory becomes a valid store the moment it is a git repository.

Every change to the store is a git commit. A write names the commit's title line in `commit_title`, one line of at most 72 characters, and may add the rest of the commit message in `commit_body`, any number of lines. The server adds its own `key: value` lines after the body, naming the file written and the author. A write carries the version of the file it was based on, and is refused if someone else changed the file in between.

### Settings

Everything that changes what the agent experiences lives in `config.yml` at the root of the store, versioned like everything else; where the server listens, what it writes and how long it keeps it stay on the command line. A missing file means all defaults, and a commit changing the file takes effect at the next event in every session.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `reminder_tokens` | integer or null | `null` (off) | Deliver everything that applies again this many context tokens after it was last shown: pinned memories in full, the others as their description |
| `interrupt_on` | enum (`never`, `new_only`, `new_and_changed`) | `new_only` | Hold a tool call before execution when eligible pinned memories arrive: `never` disables holding, `new_only` holds only for unseen pinned memories, `new_and_changed` also holds for edits to already-seen pinned memories |
| `interrupt_on_session_memories` | bool | `false` | Allow pinned memories in a `session:` scope to hold a tool call; off, session-scoped pinned memories are delivered without interrupting execution |
| `interrupt_exempt_tools` | list of strings | `[]` | Tool names never held, by exact match on the tool name; Claude Code's `StructuredOutput` and `SubagentHandback` control tools are never held whatever this says |
| `trigger_exempt_tools` | list of strings | `[]` | Tool names whose inputs and results are never matched against triggers, by exact match on the tool name; the store's own MCP tools and harness control tools are never matched whatever this says |
| `subagents_inherit_scopes` | enum (`none`, `session_only`, `all`) | `all` | Which scopes a subagent starts with from its parent: `none` starts with only `global` and `machine:<name>`, `session_only` also includes `session:<machine>/<id>`, and `all` copies every active scope of the parent |
| `deliver_descriptions` | bool | `true` | Deliver the description of each memory that applies and is not pinned, so the agent knows it exists and can ask for the full text; `false` delivers nothing about those memories, the agent has to list them itself |
| `tool_result_match_limit` | integer | `262144` | Bytes of a tool result matched against triggers |
| `answer_file_threshold` | integer or null | `10000` | Characters of a hook answer above which Claude Code saves it to a file and shows the model a preview; an answer past this opens with a notice to read the file; `null` sends no notice |
| `announce_empty_scopes` | bool | `false` | Name a scope in the rendered context when it becomes active but delivers nothing; off, nothing is said about it |
| `characters_per_token` | number | `3.5` | Characters of delivered text per token, for every token figure the server reports; 3.5 is Anthropic's published figure for Claude |

`config.yml` also carries a server-owned `format_version` integer used by store migrations (`forgetmenot migrate --store PATH`, also applied automatically on startup). An unknown key, or a value of the wrong type, is a validation error: `forgetmenot check` reports it and a write is refused. The settings are part of the store, so a branch may change them and land like any other change.

## Interfaces

- `POST /hook`: the hook endpoint, called by `forgetmenot-hook` on every hook event of either harness.

Claude Code does not show the model a long hook answer. Past 10 000 characters (Claude Code 2.1.270; the length in UTF-16 code units) it writes the answer to a file under the session's `tool-results` directory and shows the model the file's path and the first 2000 characters, cut back to the last newline when that lies past the first 1000. An answer longer than `answer_file_threshold` therefore opens with a short notice telling the model to read the file in full before doing anything else; the notice sits inside the part of the preview that is never cut. The notice is a workaround: the server still records every memory in such an answer as delivered, and the fix, an answer budget with the rest carried to the next event, is [issue 19](https://github.com/ArviFoxy/forgetmenot/issues/19).
- `/mcp`: MCP over streamable HTTP, for the agent.
- `/api/*`: the JSON API used by the frontend. `GET /api/scopes` answers one row per scope that exists, carrying its `id`, its `kind`, the `name` of a session and the `file` of a scope that has one.
- `GET /api/history?before=<oid>&limit=<n>`: the store's commits on `main`, newest first, each with its oid, time, author, title and body. `before` starts the page after that commit and `next_before` in the answer is the value that reads the next page, `null` at the end of the history. `limit` defaults to 50 and is capped at 200.
- `GET /api/history/<oid>`: one commit with every file it changed, each carrying its status, its own diff, and the `memory_id` or `scope_id` the file holds.
- `GET /api/contexts/<key>/prompt?mode=due|all`: the text one context would be given, rendered by the renderer the hook uses and recording nothing. `due` is what its next hook event would deliver; `all` is every pinned memory of its active scopes in full and every other memory as its description, as if the context had been told nothing.
- `GET /api/stats/*`: what the log holds. `summary` reports delivered tokens, events, held calls and forgettings over the last five minutes, hour, day and week, with the contexts live now. `series?bucket=auto|minute|hour|day` reports delivered tokens per bucket, `auto` choosing the coarsest bucket that gives a readable number of points. `session/<key>/series` reports, per hook event of one context, the context size Claude Code measured and the tokens that event's answer carried. `memories`, `scopes`, `sessions` and `triggers` report per memory, scope, session and trigger pattern, `sessions` giving one row per main context. Every one of them takes `from` and `to` as RFC 3339 times and, where it applies, `session=<key>`, `scope=<id>` and `include_subagents=true|false`, which decides whether a session's subagents count towards it and is on by default; an unreadable time, bucket or flag is a 400 and a context the log has no event of is a 404. Every token figure is `chars / characters_per_token` rounded up, computed here so the frontend converts nothing.
- `GET /api/activations/export`: streams matching scope activation log entries as newline-delimited JSON (`application/x-ndjson`), oldest first. Takes `from`, `to`, `session`, `scope`, `include_subagents=true|false` (default `true`) and `include_messages=true|false` (default `false`, attaching the full matched message text when `true`). Returns 404 when `--no-activation-log` is set.
- `/`: the frontend, served from `web/dist`.

Claude Code templates for the hooks block and the MCP registration are in `examples/claude-code/`, and Antigravity's two files are in `examples/antigravity/`. An example store is in `examples/store/`.

### MCP tools

Memory tools read and change the store; every change is one commit, titled by the write's `commit_title`, with `commit_body` as the rest of its message when it is given.

| Tool | What it does |
|---|---|
| `memory_index` | List memories with their descriptions, pinned flags and scopes |
| `memory_get` | Read one memory |
| `memory_history` | List the commits that changed one memory, newest first, each with its oid, time, author, title and body |
| `memory_blame` | Read one memory's file line by line, each line with the oid, time and author of the commit that last changed it |
| `memory_put` | Create a memory or replace one whole, including any extra metadata keys |
| `memory_replace_text` | Replace one exact snippet in a body, leaving the rest as it is |
| `memory_set_fields` | Change the description, the pinned flag, scope, source or extra metadata keys without touching the body |
| `memory_rename` | Move a memory to a new id |
| `memory_delete` | Remove a memory; its history stays in git |

A write through these tools records the writer's own session as having seen the new version, the same way `memory_get` does, so the change is delivered to every other session and subagent but not back to its writer; a write on a branch does this when the branch lands.

Scope tools read and change the scopes themselves, so the agent defines a scope and its triggers without leaving the session; every change is one commit and the triggers then fire in every session.

| Tool | What it does |
|---|---|
| `scope_index` | List every scope that exists with its kind, the name of a session scope and the file of a scope that has one |
| `scope_get` | Read one scope's file: its implies, triggers, message, forget rule and version |
| `scope_put` | Create a scope or replace its file whole, with the triggers, implies, message and forget rule it keeps |
| `scope_delete` | Remove a scope's file; refused while a memory is in the scope or another scope implies it, naming those files |

`global`, `machine:<name>` and `session:<machine>/<id>` have no file: `scope_index` lists them, and `scope_get` and `scope_delete` refuse them as having none.

Two scope tools read the scope activation log, which has one entry for every time a scope went from off to on in a session or a subagent, with the cause: a trigger match, an `implies` of a scope that came on in the same step, inheritance by a subagent from the context it was started from, `session_scope_on`, or `session_inherit`. A trigger that fires on a scope already on, a scope turned off, and a session start or compaction carrying the active scopes over add no entry. A trigger that matches a scope the context keeps off adds one entry per event with the cause `kept_off` and the same evidence as a trigger entry; the scope stays off.

| Tool | What it does |
|---|---|
| `scope_activations` | List entries, newest first or oldest first, filtered by `session` (a session's key reads its subagents too unless `include_subagents` is false; a subagent's key reads that subagent), `scope`, and `from`/`to` as ISO 8601 times. `limit` defaults to 50 and is capped at 200; `next` in the answer is the `before` (newest first) or `after` (oldest first) of the next page. A trigger entry carries the trigger as its scope file writes it, the scope file's version, the field the text came from, the text's length in characters, and the evidence: for a regex trigger the pattern, the start and end of the match in characters, and the matched text, cut to 200 characters in the list. An implied entry names the implying scope and its entry; an inherited entry names the parent context and the parent's entry for that scope; a `session_inherit` entry names the source session. The full message text is not in the list |
| `scope_activation_get` | Read one entry by id with the full text the trigger matched |

What a trigger records beyond the columns every entry has (time, machine, session, agent, scope, cause) is JSON, the trigger definition and the evidence, so another kind of trigger needs no change to the log's tables or tools.

Settings tools read and change the store's behaviour settings; a change is one commit and is in force for every session.

| Tool | What it does |
|---|---|
| `settings_get` | Report every setting with the value in force, its version and the schema |
| `settings_set` | Change one setting, leaving the rest of the file as it is |

Session tools change what the calling session receives and never touch the store.

| Tool | What it does |
|---|---|
| `session_scopes` | Show the active scopes, the scopes available, and among those the scopes kept off |
| `session_scope_on`, `session_scope_off` | Turn a list of scopes on or off for this session, all in one call. With `keep_off`, `session_scope_off` keeps them off for the rest of the session: no trigger, implying scope or inheritance turns them on, and a subagent started afterwards keeps them off too, until `session_scope_on` names them |
| `session_inherit` | Take over another session's active scopes and its private notes |

Every session tool takes the session key that the first hook event of the session prints.

Statistics tools read the server's statistics database and never touch the store or any session.

| Tool | What it does |
|---|---|
| `stats_report` | Run one aggregated report (`summary`, `memories`, `triggers`, `scopes`, `sessions`, `denies`, `latency`, `series`, or `session_series`) with optional `from`, `to`, `session`, `scope`, `include_subagents`, and `bucket` filters, matching `/api/stats/*` |
| `stats_log` | Read keyset-paginated raw rows (`{ entries, next }`) from `hook_events`, `trigger_fires`, `deliveries`, or `tool_calls`, filtered by `from`, `to`, `session`, `scope`, `memory`, and `include_subagents`, newest or oldest first (`limit` default 50, max 200) |

### Branches

To land several changes as one commit, work on a branch:

```
branch_create                     start a branch from main
memory_put ... branch=<name>      any write, made on the branch instead of main
branch_diff                       see what the branch would change
branch_land commit_title="..."    merge into main as one commit with that title
branch_abandon                    throw the branch away
```

Nothing on a branch reaches any session until it lands. The commit a land makes carries the `commit_body` given to `branch_land`, then the title of every write on the branch with that write's own `commit_body` beneath it. A write on a branch is checked on its own; cross-document rules (such as whether every named scope exists) are checked when the branch lands, so scopes and memories that reference each other can be written in any order, and pre-existing unrelated errors on `main` do not block landing. Landing is a three-way merge, so changes made on `main` in the meantime are kept, and two branches that edited different parts of the same memory both land. When the branch and `main` changed the same lines, landing reports the file with its three versions and leaves everything as it was; write the version you want on the branch and land again. Branches are ordinary git refs under `tx/`, so nothing about them is lost on a restart.

## Running

```
cargo build --release
(cd web && npm ci && npm run build)
forgetmenot check --store /path/to/store
forgetmenot migrate --store /path/to/store
forgetmenot serve --store /path/to/store --listen 0.0.0.0:7373 --web-dist web/dist \
    --state-path /var/lib/forgetmenot/contexts.json --stats-path /var/lib/forgetmenot/stats.sqlite \
    --allowed-host memory.example:7373
forgetmenot stats --stats-path /var/lib/forgetmenot/stats.sqlite
forgetmenot export --stats-path /var/lib/forgetmenot/stats.sqlite --table activations --include-messages
```

`--allowed-host` lists every `Host` header value clients use to reach `/mcp`; loopback is always accepted. Session state and open branches are kept indefinitely unless `--context-retention-days` or `--branch-retention-days` is set. How the server behaves towards the agent is the store's own [`config.yml`](#settings), not a flag. `forgetmenot stats` prints the same statistics the frontend shows, with byte counts in the unit that fits them (`24.6 KB`, `1.2 MB`, 1024 per step) and token figures through the same conversion the routes use; it reads a file rather than a store, so it divides by the documented default of 3.5. `--json` prints raw byte and character counts. `forgetmenot export` streams rows from `--table activations|hook_events|trigger_fires|deliveries|tool_calls` (default `activations`) as NDJSON to stdout in bounded batches, with `--from`, `--to`, `--session`, `--scope`, `--memory`, `--exclude-subagents`, and `--include-messages`.

The scope activation log is on by default. It stores, in the statistics database, the full text of every message that turned a scope on: the user's prompt, the assistant's message, the tool input or the tool result as the trigger matched it, after the `tool_result_match_limit` cut. `--no-activation-log` turns recording off; entries already stored are kept, and the two activation tools answer that the log is turned off on this server. `--activation-log-retention-days <N>` deletes entries older than N days, and then every stored message no remaining entry refers to; without it entries are kept forever. The deletion runs with the other housekeeping after context changes and at start, whether or not recording is on.

On each machine that runs Claude Code, put `forgetmenot-hook` on `PATH`, add the hooks block from `examples/claude-code/settings-hooks.json` to Claude Code's settings with the server address and a machine name filled in, and register the MCP server with `claude mcp add --transport http forgetmenot http://SERVER/mcp`.

On each machine that runs Antigravity, put the same `forgetmenot-hook` on `PATH` and install the two files of `examples/antigravity/` with the server address and a machine name filled in. One machine can run both harnesses against one server; the machine name is the same for both.

## State the server holds

*Persistence* says where the state lives and when it is written. *Durability* says what an unexpected stop, a crash or a power loss, can cost; a normal restart loses nothing in any row.

| State | Persistence | Durability |
|---|---|---|
| Scopes, memories and settings | git repository; every change is a commit, written before the request is answered | Durable once the files have been flushed to disk |
| Open branches and their commits | git refs and objects in the same repository | Same as above |
| Parsed catalog and compiled triggers | in memory, derived from the repository's head; rebuilt whenever it moves | Nothing to lose; rebuilt on start |
| Context state (active scopes, what each context has seen) | in memory; snapshot to a JSON file about a second after each change and on shutdown | A crash loses at most the last second of changes |
| Statistics | sqlite in write-ahead-log mode; each record committed as it is written | Durable once written; a crash can lose only records still in the queue |
| Scope activation log and the messages it stores | the same sqlite database, written by the same writer | Same as the statistics |
| MCP transport sessions | in memory | Lost; clients reconnect |

## Testing

A guarantee is tested at the lowest level where its failure is visible, once, and a higher level tests only what emerges there.

Paths below without a crate are under `crates/forgetmenot-server/`.

| Level | What belongs there | Files |
|---|---|---|
| Units | Pure rules: id forms, frontmatter parsing and rendering, trigger compilation and matching, validation, settings parsing, which texts an event contributes, what a context is owed, how it is rendered | `#[cfg(test)]` beside the code, on the store fixture in `src/test_support.rs` |
| Store | git behaviour: compare-and-swap commits, branches, landing and conflicts, history, blame, diffs, catalog loading, retention | `tests/store_test.rs`, `tests/branch_test.rs` |
| Operations | Application rules over the store, the registry and the statistics, called in-process with no HTTP: write semantics, own-write marking, the scope index, the rendered prompt, the contexts order, history paging, the session operations, the scope activation log | `tests/operations_test.rs`, `tests/activation_log_test.rs` |
| Interface contracts | One test per route and per tool: status codes, JSON shapes, parameter parsing, the tool list, the error texts the model reads | `tests/api_test.rs`, `tests/mcp_test.rs`, `tests/hook_test.rs` |
| Hook client | Argument parsing, transcript and subagent-metadata reading, forwarding the answer unchanged, failure modes | `crates/forgetmenot-hook/tests` |
| Scenarios | What emerges only when Claude Code drives the server over time: event order and harness semantics, cross-context effects, persistence across a restart, what the model was shown | `tests/scenario/`, `tests/scenarios_*.rs` |
| Antigravity sessions | What emerges only when Antigravity's events follow each other: a memory that a tool call or the end of a turn makes due waiting for the next model call, and the client run the way Antigravity runs it | `tests/antigravity_test.rs` |
| Limits | The runtime limits below | `tests/limits_test.rs` |
| Frontend units | Model logic (the tree, the tag field, addresses, settings, the memory draft, units) and the rendering decisions that are not model logic | `web/tests` |
| Frontend flows | The page and the server acting together: a write that has to land in the store, a refusal that names what refers to the item | `web/e2e/edit-flow.spec.ts` |
| Frontend look | Screenshots and contrast, as recorded judgments of the look | `web/e2e/visual.spec.ts` |

The scenario library is `tests/scenario/`. A `World` is a running server on a store from a builder (`Store::example()` or `Store::empty()`, then `.memory(..)`, `.scope(..)`, `.file(..)`, `.without(..)`) under settings the world builder sets, with the clock, `restart()`, `edit_outside(..)` and reads through the API. A `Claude` is the harness simulator for one machine, and a `Session` is one conversation on it: `start_in`, `prompt`, `says`, `tool`, `cd`, `compact`, `subagent`, `resume`, `rename`, `at_tokens`, plus `context()` and `model_saw_full(..)` for what the model could actually read. `mcp()` on a session calls this server's own MCP tools, each wrapped in the `PreToolUse` and `PostToolUse` Claude Code sends around it. An `Answer` is one hook answer, asked with matchers: `delivers_full`, `delivers_index`, `retracts`, `announces_scope`, `delivers_nothing`, `held`, `allowed`, `is_empty_object`, `chars`. The simulator sends Claude Code 2.1.270's payloads, held to the recordings in `tests/fixtures/hooks/`, in Claude Code's order, and applies each answer as Claude Code does: a denied `PreToolUse` is followed by no `PostToolUse`, `compact()` is a `SessionStart` for the rebuilt conversation and then a `PostCompact`, and a subagent is a `SubagentStart` on the parent beside a child context with its own id. A scenario is an ordinary test:

```rust
#[test]
fn an_unpinned_arrival_holds_nothing() {
    let world = World::new().store(Store::example()).build();
    let session = world.claude("alpha").session();

    session.start_in("/home/dev/parts");
    session.tool("Bash", bash("ls ./rocket-frames"))
        .assert(|answer| {
            assert!(answer.allowed());
            assert!(answer.delivers_index("rocket-stages"));
        })
        .run();
}
```

Every test is named for the failure it detects and states where its expectation comes from, and a new test lands at the lowest level where its failure is visible.

### Runtime limits

These are requirements, checked by tests:

- `cargo test --workspace` under 60 s
- `POST /hook` p99 under 50 ms on loopback with the example store
- `forgetmenot-hook` end to end under 30 ms with a 40 MB transcript, at every event but SessionStart
- `forgetmenot-hook` at SessionStart under 200 ms with a 40 MB transcript
- `npm test` and `npx playwright test` together under 5 minutes

## License

MIT or Apache-2.0, at your option.
