## A pure kernel decides; the runtime acts

**Decision.** `borril-kernel` is a synchronous function, `step(state, event) -> effects`, with no async, database or I/O. `borril-runtime` performs the effects and feeds the results back as events.

**Why.** Agent harnesses tend to grow into a few huge files where retry, streaming, tool and persistence logic are tangled together. Then nobody can say what happens when a stream fails halfway through a tool batch. Keeping every decision in one pure function means each rule can be tested in microseconds without mocks, randomized sequences can check the invariants, and a crashed turn can be rebuilt by replaying events.

**Code.** [crates/borril-kernel/src/step.rs](../../crates/borril-kernel/src/step.rs), [crates/borril-runtime/src/actor.rs](../../crates/borril-runtime/src/actor.rs)

## Persist before execute, and fence every commit

**Decision.** Tool calls are written to the store before any tool runs. Every state write carries the lease fence of the actor that claimed the instance.

**Why.** If the process dies between deciding to call a tool and running it, recovery must know the call was decided. Otherwise it repeats or loses the side effect. Fencing means a stale actor that lost its lease can't overwrite newer state.

**Consequences.** A process that stops cleanly in the middle of a turn, whether `borrild` is stopped for a deploy or a terminal that owns an agent exits, leaves the turn exactly as a crash would and releases its lease, so the next owner recovers it at once. A turn cut off before it recorded any tool call runs again from the start. One cut off at any later point ends as needing recovery, even during a model call with every tool result stored: a redelivered turn starts from its message, so running it again could repeat a tool that already acted, and a tool is never run twice. Only an explicit cancel by the user or the host cancels a turn. A restart is not a decision about the work, and recording it as a cancel would drop every turn in flight on each deploy.

**Code.** [crates/borril-kernel/src/step.rs](../../crates/borril-kernel/src/step.rs), [crates/borril-runtime/src/actor.rs](../../crates/borril-runtime/src/actor.rs), [crates/borril-runtime/src/store/mod.rs](../../crates/borril-runtime/src/store/mod.rs)

## Registrations are immutable snapshots

**Decision.** A registered template is an immutable snapshot of its spec, skills, tool handlers, tool permissions, hooks and plugins. Registering the same template again swaps in a new snapshot atomically. An instance takes one snapshot when it loads, together with its tools' approval settings at that moment, and keeps it until it hibernates, and instances loaded later get the newest. A tool's handler and its approval policy are registered and read together, and a host tool's approval is part of its registration on the daemon, which enforces it, never the SDK. A registration that tightens security applies to loaded instances at once, while one that loosens it waits for the next load. Each tool call runs under the stricter of the snapshot and the current registrations of the tool and the template: untrusted beats trusted, exclusive beats parallel, and asking for approval beats not asking. A call whose tool was registered again with different parameters fails without running. An approval granted for the rest of a session covers the tool definition it was granted for, and a changed definition asks again. Tightening changes only enforcement, never the tool list or the prompt. Skills, host plugins and WebAssembly plugins are immutable versions of their content, which for a WebAssembly plugin is its module and its limits: registering or loading changed content under a name adds a new version, the same content changes nothing, and a template keeps the versions that were current when it was registered. A version is never unloaded while a snapshot holds it, and it is freed with the last one, as an old snapshot is when its last instance hibernates. Built-in plugins keep their name for the life of the process, and a plugin never replaces one of another kind. Plugin code is Rust linked into the host, the host's own language behind the protocol, or WebAssembly in a sandbox, never a native library loaded at run time.

**Why.** A turn that reads its tools from one registration and their approval rules from another can run a tool that should have asked first, and looking a template up by name at every step is exactly where that happens when a host registers again while turns run. One snapshot per loaded instance gives every step the same view without holding a lock across a turn. A snapshot alone can't stop the reverse drift: a host tool is a proxy that calls whatever the host now runs under that name, so binding handlers into the snapshot doesn't keep old code running, and a busy instance that never hibernates would otherwise keep a tool trusted, unapproved or parallel long after its owner said otherwise. Taking the stricter rule is safe in both directions, because a stale rule can only make a call ask, mark its output untrusted or wait when it didn't have to. Loosening waits because a looser rule from a registration the instance never loaded is not one the running conversation was started under. Parameters can't be merged that way, and running a handler with arguments shaped for another schema is undefined, so the call fails instead. An SDK that checked approval itself would read only its own latest registration, which applies a looser setting to every loaded agent at once and leaves approval out of plugin versions and session grants. Rejecting a changed registration would break hosts that edit an agent, a skill or a plugin and reconnect to a running daemon, because the SDK sends every registration again on reconnect. The SDK reads skills and plugins given as paths again on each start and reconnect, because resending the copy it read earlier would register content the host has already edited. Resolving skills and plugins when the template is registered, not when a turn runs, means an edit reaches a template only when the host registers it again, so its prompt and tools change at one moment the host chose. A conversation never sees a version change in place: what it loaded is already in its log, and a new pinned skill reaches it only with the snapshot it takes after hibernating, as any other change to the static prefix does. Built-in plugins are compiled into the daemon and can't change. A WebAssembly module names itself in its manifest, so a host loading a file can't tell in advance which plugin it would replace: the daemon reports the name and whether anything changed, and lets a module replace only an earlier WebAssembly version of its plugin, never a built-in or host plugin that shares the name. A suspended turn resumes under the snapshot that is current when it reloads, since keeping every old version alive for hibernated instances would spend the memory hibernation exists to save. Unloading code that a running turn may still call invites use-after-free, and a native library loaded at run time shares the daemon's address space and privileges and can't be unloaded safely.

**Code.** [crates/borril-runtime/src/plugin.rs](../../crates/borril-runtime/src/plugin.rs), [crates/borril-runtime/src/runtime.rs](../../crates/borril-runtime/src/runtime.rs), [crates/borrild/src/server.rs](../../crates/borrild/src/server.rs)

## The conversation log is append-only

**Decision.** History entries are never edited. Requests are projected in three layers: a static prefix per template version, an epoch snapshot, and an append-only tail. The snapshot is frozen at the first turn and replaced only at compaction, and it is persisted so that hibernation doesn't change it. Anything that arrives later, such as recalled memories, notices, profile edits, host-state diffs or an instruction to wrap up, is appended as a new message, never written into the system prompt. The tool list stays the same for the whole conversation. Compaction moves a checkpoint forward and leaves older entries in place. Thinking blocks written before a checkpoint are dropped from the history kept after it.

**Why.** Provider prompt caches only pay off when the request prefix stays byte-identical, so anything that rewrites earlier context, even a timestamp, throws the cache away. Models that preserve thinking also check that each replayed thinking block still sits after the exact prefix that produced it, and they can reject a request that edited it. Keeping old entries also keeps every turn auditable and replayable. The regression suite renders every request for each wire adapter and fails if a request doesn't extend the one before it.

**Code.** [crates/borril-kernel/src/frame.rs](../../crates/borril-kernel/src/frame.rs), [crates/borril-kernel/src/state.rs](../../crates/borril-kernel/src/state.rs)

## Undo moves a head

**Decision.** Undo, redo and message editing never delete or rewrite entries. Undoing the last n turns appends a rewind marker that hides the entries from the first undone turn onwards. Projection, compaction and token estimates read only what is visible. Redo appends a marker that shows the most recently hidden range again. A redo stays possible until a new entry is appended or a compaction runs. Editing a message rewinds to just before that turn and queues the edited message as a new turn. The marker and the queued message are written in one transaction that also checks nothing else is queued, so the edited message runs next and a crash cannot separate the two. Redo cannot bring back what an edit replaced, because that would need a branch tree. The instance keeps its key, so `fork` is not used. Undo and redo are host-only operations. They are never tools and never triggered by model or tool text. They run only when the instance is idle: no running or suspended turn, no pending steers, no queued messages and no compaction the host asked for. Otherwise they are refused rather than queued, because those messages were written against the current head.

**Why.** Undo stops at the latest compaction's horizon, the last entry its summary request saw. Warm compaction resends the whole conversation, including the tail it keeps, so a summary can describe any turn up to that horizon. Restoring the previous summary, checkpoint and baselines would need a history of checkpoints, and a summary that has been swapped in was written from a warm cache that a restored one would not share. The cost is that once a summary is swapped in, nothing before it can be undone. A background summary that has not been swapped in yet and saw an undone turn is discarded. A compaction after an undo ends the redo. Pruning sets no horizon: it writes no summary, and its replacements are entries of the turn that pruned, so an undo that hides a pruned result also hides its replacement and the original comes back.

**Consequences.** Below the horizon, the summary, checkpoint and both baselines are unchanged. That is why the first request after an undo is byte-identical to the request at that boundary, and why the provider cache still holds it. A head move resets stateful provider continuations, because a request chained to the last response would carry the undone turns. The replay gate treats that reset as an explicit boundary: the next request must extend some earlier request, or after a rewind to the first message, repeat everything but the conversation.

Undo restores, reverts or leaves alone each part of the instance's state:

- **Derived from the visible log, so reverted:** host-truth state for the next diff, recalled context, the token-usage anchor, loaded skills, and anything else projected from entries. A skill loaded in an undone turn is unloaded, and redo loads it again.
- **Snapshotted with each message, so restored:** the last-message time. It is recorded on each user message as the previous value.
- **Never reverted:** the core profile, the vault, side effects, the epoch snapshot and the idle-compaction deadline.
  - **Core profile:** writes made in undone turns stay. The next turn re-announces them as profile notices, so the model's view matches the stored profile.
  - **Vault:** recall skips entries whose source turn is hidden.
  - **Side effects** are not undone: tool calls that ran, subagents, schedules and memory writes. The undo result lists the tool calls and profile writes so a UI can warn about them. Files a plugin keeps checkpoints of can be put back by a separate step the user confirms, described under [File checkpoints are restored only when asked](secrets-and-sandbox.md#file-checkpoints-are-restored-only-when-asked).
  - **Epoch snapshot:** undoing the first turn keeps the snapshot that turn froze. No cached prefix existed before it. The same holds for the epoch's session context: a head move never hides the entry that holds it.
  - **Idle-compaction deadline:** recomputed when it fires.
  - **Timezone:** set by the host, not by a turn.
  - **Guardrail loop state, tree budget and turn clock:** they belong to a turn and reset when it commits, so they are already clear when the instance is idle.

`/undo [n]` and `/redo` are built-in session commands, so every interface offers them from the registry. Their result is the undo report, and interfaces show which tool calls and profile writes stay done. There is no `/edit` command: editing a message needs the earlier text in front of the user, which a line command cannot give.

Hidden entries stay stored. `history` leaves them out, `export` includes them marked as hidden, and deleting the instance erases them with everything else. Subscribers get `TurnsUndone` or `TurnsRedone` with the affected turns, and event cursors stay valid. After a crash, replaying the markers in the stored log rebuilds the head and the redo stack.

**Code.** [crates/borril-kernel/src/rewind.rs](../../crates/borril-kernel/src/rewind.rs), [crates/borril-kernel/src/frame.rs](../../crates/borril-kernel/src/frame.rs), [crates/borril-kernel/src/step.rs](../../crates/borril-kernel/src/step.rs)

## Context is passed explicitly

**Decision.** The runtime passes an explicit context to every function. New code adds no task-locals, thread-locals or ambient process state; `AGENTS.md` lists the few existing exceptions.

**Why.** Task-local state is silently lost across `tokio::spawn`, and ambient state has leaked secrets and profiles between sessions in other harnesses. Explicit context makes data flow visible in the signatures.

**Code.** [crates/borril-runtime/src/context.rs](../../crates/borril-runtime/src/context.rs)

## A turn ends with an answer

**Decision.** When a turn reaches its last allowed model call, through its step limit or the shared tree budget, the model keeps its tools and is told to answer now. Any tool call it makes anyway gets an error result, and the turn ends with the text it wrote. An answer written during the wrap-up is an ordinary completed turn. When the last call writes no text, the root turn ends as budget exhausted with a fixed closing message naming the limit, as it does at the spend cap; a subagent's turn fails instead, so its parent never reads Borril's closing message as the subagent's work.

**Why.** A limit doesn't arrive by surprise. At a configurable share of the step or spend limit (`wrap_up_warning_at`), the agent is told the turn is getting close; the notice is informational and tools keep working. At the limit it is told to wrap up: finish the current step, save state, then tell the user what is done, what isn't, and that they can continue in their next message. The step limit grants a few extra wrap-up calls (`wrap_up_steps`) for this, and the spend limit an allowance ([spend caps](kernel.md#spend-caps-count-every-model-call-of-the-turn-tree)); the last of the extra calls is the final answer. A turn gets exactly these two notices, without a countdown, because repeated reminders crowd the context and make the model anxious to stop rather than to finish well. Nothing tells the model to ignore the user, and steers still reach it as usual.

**Consequences.** In the development profile a turn has no step limit unless the host sets one, so by default it ends when the model answers; the production profile caps it at the configured step limit ([profiles](kernel.md#two-profiles-development-and-production)). Current models carry long tasks through hundreds of tool calls, and agents such as Codex and Hermes stop when the model stops calling tools, not at a count. A fixed cap of a few dozen calls cut real work short and made agents look as if they gave up. Context compaction, an optional wall-clock budget per turn and cancellation bound a long turn instead, and a host that wants a hard cap still sets one.

A turn that fails silently at its step limit leaves the user with nothing for the work already done. Marking a wrap-up answer as budget exhausted would label the model's real answer as Borril's stand-in, so the flag means only that the closing message replaced the answer. Removing the tools to force an answer would rewrite the start of the request, which loses the prompt cache and, on models that preserve thinking, invalidates earlier thinking blocks.

**Code.** [crates/borril-kernel/src/step.rs](../../crates/borril-kernel/src/step.rs), [crates/borril-kernel/src/budget.rs](../../crates/borril-kernel/src/budget.rs)

## Two profiles: development and production

**Decision.** A runtime runs under one of two profiles, `development` (the default) or `production`. The daemon resolves the profile from `--profile`, else `BORRIL_PROFILE`, else the config file, else `development`, and records which source chose it. The defaults for both profiles live in one table in [`profile.rs`](../../crates/borril-runtime/src/profile.rs) so they can be compared at a glance; this document records the decision, not the values.

**Why.** A profile is explicit configuration rather than inferred from the host or build type: a production deployment silently running without caps is costly, and a laptop refusing to start is disruptive. Recording the source makes the startup choice visible in logs and errors. Each limit is resolved in one order, lowest first: the table, the config file, daemon flags or builder calls, then the agent's own setting. An agent's own setting always wins, because the developer who wrote it knows that agent best. Development keeps generous limits so long tasks aren't cut short while building; production bounds what one runaway turn or one user can cost before anyone notices.

**Code.** [crates/borril-runtime/src/profile.rs](../../crates/borril-runtime/src/profile.rs)

## A limit is unset, unlimited or a value

**Decision.** A limit an agent leaves unset is filled from the active profile when the agent is registered, so the same code gets production caps in production. Saying "no limit" is a separate, explicit value (`Limit::Unlimited` in Rust, `UNLIMITED` in Python and TypeScript, `"unlimited"` in the config file). Before, "no limit" was a large number and "not set" was the absence of a field, so an agent could not opt out of a profile's cap, and a stored snapshot could not tell which was meant. Snapshots written before the change read the old maximum as unlimited.

**Code.** [crates/borril-kernel/src/limit.rs](../../crates/borril-kernel/src/limit.rs), [crates/borril-runtime/src/profile.rs](../../crates/borril-runtime/src/profile.rs)

## Spend caps count every model call of the turn tree

**Decision.** A turn's spend cap covers everything the turn causes: its own model calls, its subagents', the permission judge's, and compaction's. Money is counted in whole micro-dollars so that budgets compare exactly.

**Why.** The cap plus the wrap-up allowance is a hard ceiling that no call passes. Before every model call, root or subagent, judge or compaction, the runtime reserves the call's worst case on the tree's shared budget in one atomic step: its input at the higher of the input and cache-write prices, padded by a fifth and 256 tokens because the token count is an estimate, plus its full output budget at the higher of the output and reasoning prices, capped at the configured output maximum. After the call the reservation is replaced by the actual cost, again in one step. Checking between calls, as before, let a turn overshoot by one call for every agent running at that moment, and a cap that can be passed is not a cap a business can price against. A call that doesn't fit is first given fewer output tokens, down to the minimum call output tokens; one that still doesn't fit is not sent. The reservation lives in the runtime because pricing does, and the kernel only learns that a call could not be afforded, so it stays free of I/O. The ceiling holds as long as the provider honours the output limit and the input estimate is within its padding; a call whose provider reports more is charged its real cost.

**Consequences.** The first call that doesn't fit under the cap starts the wrap-up. The allowance is reserved for the root agent, which talks to the user: no subagent starts or resumes, running subagents are stopped through the ordinary stop path with their history kept, each hands its parent its latest text, and a parent waiting on one is released at once. The root is told to wrap up and keeps its tools within the allowance; compaction doesn't run during it, and judge calls count against it. When even the wrap-up can't afford a call, Borril ends the turn itself with a short fixed closing message and a `budget_exhausted` outcome the host can tell apart. An allowance of 0 stops strictly at the cap. The model can neither ask for the allowance nor extend it, and no tool, command, steer or message changes a limit: the notices are fixed Borril text in the wrapper untrusted text can't forge, recorded in history with kernel-only metadata, and the budget never reads them.

The notices leave dollar amounts out by default (`wrap_up_notice_amounts` turns them on). A model that sees a price tag tends to economise in ways the user doesn't want, such as skipping a check or cutting an answer short, and a figure in the prompt changes from turn to turn, which costs prompt-cache hits. Hosts get the amounts directly instead: the running turn's spend, reservations, cap, allowance and whether it is wrapping up are in its inspection and in each usage event.

The spend survives a restart: a suspended turn keeps it in its snapshot, and a turn redelivered after a crash recounts it from the traces of its root turn. Every priced call, including subagent, judge and compaction calls, is traced under the root turn's id for this reason. A call cut off by the crash has no trace and isn't counted, and reservations held at the crash are released. A redelivered turn that had started its wrap-up finds the wrap-up notice in its history and continues under the ceiling.

The daily cap counts the same costs per user, where the user is the instance key across all agents the store holds, registered or not, and their subagents, over a rolling 24 hours rather than a calendar day, so a user's allowance doesn't reset all at once at midnight in one time zone. Scheduled and proactive wakes count and are refused like any turn. When a user is at the cap, new turns are refused with a typed error that says when the cap resets. A message accepted before the cap was reached is checked again when its turn would start, and fails with the same text before any model call, because a user could otherwise queue any number of turns while the first one runs. A turn already running finishes under its own cap, because cutting it off would leave work half done. The host can set a different cap per user, such as for a paid tier; the override is stored, and deleting the user removes it.

The store records each priced call in a spend ledger under the root session's key when it writes the call's trace, in the same transaction, and the cap reads only the ledger. Counting the traces themselves let a user get their allowance back by deleting what incurred it: the model can discard its own subagents, and a host's "new chat" deletes a session. The ledger holds only the key, the time and the cost, so keeping it after a deletion keeps no conversation data, and it is unaffected by discarding subagents, deleting sessions or agents, and pruning traces. Deleting the user (`delete_key`) clears it with the user's cap, because erasing a person outweighs the few dollars of allowance it hands back. Entries older than 24 hours are dropped when the same user makes a new call. Pruning still keeps traces younger than 24 hours, because a redelivered turn recounts its spend from them.

**Code.** [crates/borril-kernel/src/budget.rs](../../crates/borril-kernel/src/budget.rs), [crates/borril-runtime/src/spend_gate.rs](../../crates/borril-runtime/src/spend_gate.rs), [crates/borril-runtime/src/spend.rs](../../crates/borril-runtime/src/spend.rs)

## Production refuses to start in a state it cannot keep

**Decision.** In production, Borril checks at startup, and at each agent registration, what it would otherwise find out mid-turn. It refuses:

- a model whose provider has no credentials;
- a model the catalog doesn't know;
- a model with no price while a spend cap is set, because the cap could never fire. A price counts whether it comes from the catalog or is registered in code before the agent that uses the model;
- a model an agent can be switched to that has no credentials, no catalog entry or no price;
- a permission judge model that can't be resolved;
- an in-memory database or a temporary sandbox directory, since both lose data on restart;
- a database with an older schema, until `borrild upgrade` has run;
- the `allow_all` permission mode unless the host confirms it.

**Consequences.** Each refusal names the setting to change. Production logs JSON by default, and a health check is available to process supervisors. Development keeps its leniency so trying Borril needs no setup.

**Code.** [crates/borril-runtime/src/production.rs](../../crates/borril-runtime/src/production.rs), [crates/borrild/src/launch.rs](../../crates/borrild/src/launch.rs)

## Behaviour is gated by deterministic replay

**Decision.** Regression tests replay scripted provider streams, and `borril-eval` grades the recorded trajectories. Live models are used for comparison runs, not as a gate.

**Why.** Live models are slow, costly and nondeterministic, so a gate built on them either flakes or gets ignored. Scripted replay makes a regression in turn behaviour fail the same way every time.

**Code.** [crates/borril-eval/tests/regression_suite.rs](../../crates/borril-eval/tests/regression_suite.rs), [crates/borril-providers/src/lib.rs](../../crates/borril-providers/src/lib.rs)
