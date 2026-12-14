# Design decisions

Each entry gives the decision and the reason for it. Change a decision only when you can answer its reason.

## A pure kernel decides; the runtime acts

`borril-kernel` is a synchronous function, `step(state, event) -> effects`, with no async, database or I/O. `borril-runtime` performs the effects and feeds the results back as events.

Agent harnesses tend to grow into a few huge files where retry, streaming, tool and persistence logic are tangled together. Then nobody can say what happens when a stream fails halfway through a tool batch. Keeping every decision in one pure function means each rule can be tested in microseconds without mocks, randomized sequences can check the invariants, and a crashed turn can be rebuilt by replaying events.

## Persist before execute, and fence every commit

Tool calls are written to the store before any tool runs. Every state write carries the lease fence of the actor that claimed the instance.

If the process dies between deciding to call a tool and running it, recovery must know the call was decided. Otherwise it repeats or loses the side effect. Fencing means a stale actor that lost its lease can't overwrite newer state.

## One instance per user or scope, as a virtual actor

An agent instance is identified by template and key, and serves exactly one user or scope. Instances are loaded on demand and hibernate to zero memory when idle. Chats, tool waits, approvals and subagents all use the same primitive: suspend, persist and resume.

Most agents are idle most of the time, so idle cost decides how many a deployment can hold. Other harnesses run separate engines for chat, workflows and approvals, which then disagree about state. Shared multi-user sessions are out of scope; give each user their own instance.

## The host owns users and policy

The host application registers agents, tools, skills, plugins and hooks in code, and is the only peer of the daemon. Borril has no user-facing gateway or authentication of its own.

Borril is a component inside a product, not a product. The host already knows who the user is, what they may do and what the authoritative data is. Duplicating that inside Borril would create a second source of truth and a second attack surface.

## Agents keep their own schedules

An instance can hold durable schedules: a one-off time, or a fixed interval. When a schedule is due, the runtime delivers its message through the instance's mailbox like any other dispatch, waking the agent from hibernation or after a restart. Each firing is recorded with a stable dispatch ID before it is sent, so a restart never fires it twice. Both the host and the agent itself, through a tool, can create and cancel schedules. A repeating schedule that comes due while its previous firing is still queued or its turn is still running or waiting for an approval skips that firing instead of queueing another. A one-off firing whose turn fails is fired again up to three times, one, two and four minutes later.

An agent that can only answer when spoken to can't follow up, check back on a long job or work through a task over hours. A busy agent that queued every missed firing would work through a backlog of identical messages once it was free. An agent that schedules its own next step loses the whole chain when one turn fails, for example during a provider outage, so a failed one-off retries, and the host still sees each failure. Hosts that build this themselves need a second store, a second recovery path and a timer per agent, which defeats hibernation. The store already keeps a durable deadline per instance for idle compaction, so a schedule is the same mechanism with a message attached. Firing through the mailbox keeps the kernel unchanged and gives scheduled turns the same persistence, fencing and recovery as every other turn.

## Agents know the time from their history

Each message that starts a turn, whether from the user, the host or a schedule, carries a stamp with the date, weekday, local time, UTC offset and time zone, plus the time elapsed since the previous message when there was one. The stamp is rendered once, when the message is committed, and stored as text. The time zone belongs to the instance and is supplied by the host. An optional wall-clock budget per turn appends the time used and remaining after each tool result, and a turn that runs out ends with an answer like one that reaches its step limit. Tools still running when the budget runs out are stopped, and each gets a result saying so. Time a turn spends suspended for the host does not count against its budget, but a turn redelivered after a crash keeps counting from when it first started. A subagent's brief carries no stamp.

Models can't tell what day it is or how long ago the last message was, and they get date arithmetic wrong, so the harness states both and does the subtraction. Absolute timestamps alone help only a little ([Cheng et al.](https://arxiv.org/abs/2510.23853)), while explicit elapsed and remaining time measurably changes behaviour ([Sehgal et al.](https://arxiv.org/abs/2601.13206), [Liu et al.](https://arxiv.org/abs/2511.17006)). The current time never goes into the system prompt, because that would rewrite the cached prefix every turn. Rendering stamps at projection time instead of at commit would rewrite every earlier message whenever the time zone or format changed. A budget checked only when a tool finishes would let one slow tool hold the turn as long as it liked. An approval can wait for hours, and counting that wait would end the turn as soon as it resumed. A crash is different: the person has been waiting the whole time, and restarting the clock on each redelivery would let a turn that keeps crashing run without end. A brief is written by the parent in the same moment, and the parent's conversation already holds the time.

## Proactive wakes end silently unless the agent acts

A template can opt into proactive wakes: a standing instruction checked on an interval or when the host reports an event, only inside the user's active hours and under a daily cap. The interval is optional. Each instance's timed wakes are one repeating schedule, armed when the instance is first loaded, so they survive restarts and wake a hibernated agent like any other schedule. The host can also ask for a check at any time and pass the event that prompted it; the model sees the event next to the standing instructions, and a turn the check starts receives it too. A host check may be forced past the active hours and the daily cap, never past a running turn or a pending approval. A wake is skipped while a turn is running or the instance is suspended. Each wake first asks the model, in a side request that is not committed, whether anything needs doing now, and parses its answer strictly; an answer that isn't a well-formed decision counts as not acting. Only a structured decision to act starts a real turn, whose output reaches the host like any other turn. A decision not to act leaves no trace in the history. Failures are always reported to the host: a failed check is stored with the instance's events, like the end of a turn. The end and suspension of proactive turns and failed checks reach the host from the store, in the order they were stored, once a host that registered the template is connected. A host that reconnects passes the position of the last event it saw and receives the rest again, and drops any it already handled.

Proactive assistants interrupt too often: even fine-tuned models raise false alarms on about half of the events where help isn't needed ([Lu et al.](https://arxiv.org/abs/2410.12361)), and unwanted interruptions disrupt users' work ([Pu et al.](https://arxiv.org/abs/2502.18658)). The defaults therefore favour precision: off unless enabled, at most hourly, and quiet outside active hours. A check prompted by an event is cheaper and more relevant than one on a timer, because it runs only when something has changed and tells the model what changed; a host trigger without an event would just be a timer run by the host, so events are what make on-demand checks worth having. Committing a turn for every check would grow the history and the next request with every heartbeat, while the side request leaves the conversation unchanged. Timed checks are at least an hour apart, so the provider's prompt cache has usually expired by then: a check against a cold cache sends no cache breakpoints, because writing a cache that the next check won't read costs more than plain input, and asks for the least reasoning the model allows. A check against a warm cache, typically one the host triggers soon after a turn, keeps the breakpoints and the template's reasoning settings so it reads the cache, since changing reasoning settings invalidates the cached conversation. Either way the decision is capped at a few hundred output tokens, and a cut-off decision is reported as a failure. Borril still never contacts users itself: the host decides whether a proactive message becomes a notification. Unlike a reply the user waits for, nobody asks for a proactive reply, so one sent only to whoever is connected when the turn ends is lost if the host is restarting or the turn ends during recovery; delivering from the store makes it reach the host at least once, and the position lets the host deliver it to the user exactly once.

## Deleting a user's data stops everything first, then forgets in one transaction

The host deletes a user's data by instance or by key across every agent, and can export the same data first. Deletion marks the instance and its subagent tree as being deleted, so dispatches, resumes, spawns and schedule firings for them are refused. It stops the instance and every subagent, waits for them to end, lets each plugin remove what it keeps outside the store, such as a sandbox workspace, and then removes all rows of the instance and its subagents, including their recall index and subagent records, in one store transaction. No tombstone is kept: a later message starts a new, empty conversation. A subagent record can only be written while its parent's instance exists, so a spawn cut off by the deletion can't recreate a child afterwards. Forks are independent copies and are not deleted with their source.

A user who asks to be forgotten has to be forgotten by recall too, not only by the visible history, and a restart must not bring anything back. Removing rows while a turn, a child or a timer still runs lets that work write them again, so the instance stops first. One transaction means a crash leaves either everything or nothing, and plugin data goes first because a failed plugin can then be retried with the store untouched. A tombstone would keep the key of a user who asked to be forgotten and block the host from reusing it.

## Plugins are loaded once and enabled per template

A plugin bundles tools, skills, hooks and an instruction fragment under one name. Each version of a plugin is loaded once per process and shared by every instance that uses it. Templates enable plugins by name, and the set belongs to one registration of the template, never changed while an instance is loaded. A plugin can be written in Rust, in the host's language through the SDK, or in any language that compiles to WebAssembly. A WebAssembly plugin is compiled once and runs in a fresh instance for every call under fuel, memory, time and output limits that cover its start function. Its only imports write a log line and read the clock. Its limits belong to its version, like its code.

Capabilities such as a sandbox, a browser or a code runner are reused across many agents, and wiring their tools, skills and prompts one by one is where embedding a harness gets tedious and error prone. Loading a plugin per instance would multiply its memory by the number of agents, which is exactly the cost hibernation exists to avoid, so per-instance state is created only when a call needs it. Fixing the set per registration keeps the tool list and the static prefix stable, which the prompt cache depends on. A plugin that agents need with different settings is registered as named variants, such as `sandbox` and `sandbox-net`, which may provide tools of the same names; a template enables at most one of them. Settings chosen per template inside one plugin would have to be looked up on every call and would change a tool's trust and instructions without changing the plugin, while a variant keeps every setting fixed for the registrations that use it.

WebAssembly lets plugins be written in any language and shipped as one file without trusting them with the process. A fresh instance per call means no guest state survives a call or passes between agents, and an idle plugin holds only its compiled code. The modules run in an interpreter, wasmi, rather than a JIT, because plugin tools are short computations and an interpreter keeps the build small and portable. A plugin cannot reach files or the network, so its output depends only on its arguments and the time, nothing untrusted can enter the context through it, and its tools can be trusted. Log lines are rate limited and never reach the model, so a plugin can report what it did without opening a channel into the context. Limits belong to a version instead of changing in place because every agent shares a plugin, and changing them under running turns would make a call's budget depend on when it started.

## Sandboxed commands run under limits and workspaces expire

Each sandboxed command runs under resource limits on CPU time, memory, processes, file size and open files, set with `ulimit` inside the sandbox before the command starts, and in a cgroup of its own when the host delegates one. A command that can't get its limits doesn't run. A workspace has a size quota that the file tools enforce and `bash` reports, and a workspace unused for a set time is removed by a periodic sweep. Every call holds a shared lock on a lease file beside the workspace, and the sweep removes a workspace only while holding that lock exclusively.

Resource limits work for an unprivileged daemon on any Linux that runs bubblewrap, while cgroups need a delegated subtree that many deployments don't have, so the limits are the floor and the cgroup adds whole-command memory and process caps where it exists. Limits are per process, which is why the cgroup is the documented path for hard caps. A true disk quota needs file system support, so the plugin measures the workspace after each write and refuses further writes instead. Workspaces are created per instance and would otherwise grow without bound. A lock rather than a timestamp check decides whether a workspace is in use, because a sweep that only looked at times could remove a workspace while a long command was still writing to it.

Network access is a variant that exists only when the daemon's operator offers it, and `sandbox` never has it. Templates come from whichever host connects, so a variant that is always registered would let any host give its agents the network, and a flag that changed what `sandbox` means would make the same template reach the network on one daemon and not on another. With a fixed meaning per name, enabling a variant the operator didn't offer fails with an error naming the flag instead of running with different access.

## Registrations are immutable snapshots

A registered template is an immutable snapshot of its spec, skills, tool handlers, approval policies, hooks and plugins. Registering the same template again swaps in a new snapshot atomically. An instance takes one snapshot when it loads, together with its tools' approval settings at that moment, and keeps it until it hibernates, and instances loaded later get the newest. A tool's handler and its approval policy are registered and read together. A registration that tightens security applies to loaded instances at once, while one that loosens it waits for the next load. Each tool call runs under the stricter of the snapshot and the current registrations of the tool and the template: untrusted beats trusted, exclusive beats parallel, and asking for approval beats not asking. A call whose tool was registered again with different parameters fails without running. An approval granted for the rest of a session covers the tool definition it was granted for, and a changed definition asks again. Tightening changes only enforcement, never the tool list or the prompt. Skills, host plugins and WebAssembly plugins are immutable versions of their content, which for a WebAssembly plugin is its module and its limits: registering or loading changed content under a name adds a new version, the same content changes nothing, and a template keeps the versions that were current when it was registered. A version is never unloaded while a snapshot holds it, and it is freed with the last one, as an old snapshot is when its last instance hibernates. Built-in plugins keep their name for the life of the process, and a plugin never replaces one of another kind. Plugin code is Rust linked into the host, the host's own language behind the protocol, or WebAssembly in a sandbox, never a native library loaded at run time.

A turn that reads its tools from one registration and their approval rules from another can run a tool that should have asked first, and looking a template up by name at every step is exactly where that happens when a host registers again while turns run. One snapshot per loaded instance gives every step the same view without holding a lock across a turn. A snapshot alone can't stop the reverse drift: a host tool is a proxy that calls whatever the host now runs under that name, so binding handlers into the snapshot doesn't keep old code running, and a busy instance that never hibernates would otherwise keep a tool trusted, unapproved or parallel long after its owner said otherwise. Taking the stricter rule is safe in both directions, because a stale rule can only make a call ask, taint or wait when it didn't have to. Loosening waits because a looser rule from a registration the instance never loaded is not one the running conversation was started under. Parameters can't be merged that way, and running a handler with arguments shaped for another schema is undefined, so the call fails instead. Rejecting a changed registration would break hosts that edit an agent, a skill or a plugin and reconnect to a running daemon, because the SDK sends every registration again on reconnect. The SDK reads skills and plugins given as paths again on each start and reconnect, because resending the copy it read earlier would register content the host has already edited. Resolving skills and plugins when the template is registered, not when a turn runs, means an edit reaches a template only when the host registers it again, so its prompt and tools change at one moment the host chose. A conversation never sees a version change in place: what it loaded is already in its log, and a new pinned skill reaches it only with the snapshot it takes after hibernating, as any other change to the static prefix does. Built-in plugins are compiled into the daemon and can't change. A WebAssembly module names itself in its manifest, so a host loading a file can't tell in advance which plugin it would replace: the daemon reports the name and whether anything changed, and lets a module replace only an earlier WebAssembly version of its plugin, never a built-in or host plugin that shares the name. A suspended turn resumes under the snapshot that is current when it reloads, since keeping every old version alive for hibernated instances would spend the memory hibernation exists to save. Unloading code that a running turn may still call invites use-after-free, and a native library loaded at run time shares the daemon's address space and privileges and can't be unloaded safely.

## The conversation log is append-only

History entries are never edited. Requests are projected in three layers: a static prefix per template version, an epoch snapshot, and an append-only tail. The snapshot is frozen at the first turn and replaced only at compaction, and it is persisted so that hibernation doesn't change it. Anything that arrives later, such as recalled memories, notices, profile edits, host-state diffs or an instruction to wrap up, is appended as a new message, never written into the system prompt. The tool list stays the same for the whole conversation. Compaction moves a checkpoint forward and leaves older entries in place. Thinking blocks written before a checkpoint are dropped from the history kept after it.

Provider prompt caches only pay off when the request prefix stays byte-identical, so anything that rewrites earlier context, even a timestamp, throws the cache away. Models that preserve thinking also check that each replayed thinking block still sits after the exact prefix that produced it, and they can reject a request that edited it. Keeping old entries also keeps every turn auditable and replayable. The regression suite renders every request for each wire adapter and fails if a request doesn't extend the one before it.

## The model never owns the truth

Memory has three lanes. Host truth is read-only data supplied by the application and sent as diffs. The core profile is a small typed record the model may patch within fixed bounds. The vault is searchable long-term history. Memories recalled from it are appended to the log just before the message they were recalled for, marked as untrusted reference notes.

A model that can write authoritative state will eventually write a hallucination into it. Bounded slots stop contradictions from piling up. Recall is appended once and then becomes part of the cached prefix. Placed at the front of every request, it would change that front every turn. It is sent as user-side text, never as a system message, because it can contain text that came from untrusted sources.

## Untrusted input taints the instance

Once output from an untrusted tool enters the context, the instance stays tainted across turns and restarts. While it is tainted, memory writes are blocked and mutating tools need explicit approval. Subagents inherit the taint.

Prompt injection arrives through tool results. Taint is the simplest rule that stops injected text from acting through tools without blocking reads.

## Context is passed explicitly

The runtime passes an explicit context to every function. It uses no task-locals, thread-locals or ambient globals.

Task-local state is silently lost across `tokio::spawn`, and ambient state has leaked secrets and profiles between sessions in other harnesses. Explicit context makes data flow visible in the signatures.

## Two model roles and a fallback

A template has a primary model, an optional utility model, and an optional fallback. Compaction chooses its path by whether the conversation's prompt cache is still warm. While it is, the model serving the conversation writes the summary: it resends the conversation's own request on the same cache key, with one instruction to summarize appended. If the cache has probably expired, the conversation overflowed or the cached summary failed, a transcript capped at about 75,000 tokens is summarized instead. The utility model writes that summary, and the serving model takes over if the utility model fails. A template that names no utility model gets the cheap model the catalog names for its provider, unless the primary model already costs no more. Background review runs on the serving model, because it also extends the conversation's cached request.

Harnesses that add a hidden model slot for every helper task become impossible to reason about for cost or behaviour. Any further model use belongs outside the kernel, in something that subscribes to events. With a warm cache the history is read at the cache price, a tenth to a twentieth of fresh input, so the summary costs about as much as two ordinary turns and sees every message verbatim. That is cheaper than summarizing a transcript on the same model. A small utility model reading a transcript costs less still, but it sees truncated messages, and the summary shapes every turn until the next compaction. With a cold cache, resending would pay full price for the entire history, five to twenty-five times the warm cost. The capped transcript bounds that cost and keeps small models below their long-prompt price tier. On a cheap utility model it costs about a cent instead of tens of cents on the serving model, and most hosts never name one, so the catalog supplies it.

## Compaction starts before the context fills

Compaction has two triggers. A model call that would pass the compaction threshold, the context window minus a reserve, compacts first, inside the turn. A turn that ends within a buffer below that threshold, ten percent of the window by default, starts a summary in the background as soon as its answer is committed. The next message does not wait for it. The summary is swapped in when no turn is running. A turn that reaches the threshold before it is ready waits for the summary already being written instead of starting another. The checkpoint is persisted only when the summary is swapped in.

A conversation usually crosses the threshold at the start of a turn, after the user has been away. By then the prompt cache has expired, so compacting means a cold transcript and a reply delayed by the summary. Right after a turn the cache is warm, nobody is waiting, and the summary costs about two turns. Claude Code writes its summary ahead of the limit for the same reason. The buffer adds a few percent more compactions over a long conversation. A background summary that would not bring the context back under the buffer is skipped, because the next turn would compact again anyway. Persisting only on swap keeps the stored checkpoint consistent with the baselines each turn commit writes.

## Idle agents are compacted before their cache expires

After a turn leaves a large context, a deadline shortly before the provider's prompt cache would expire is persisted. At the deadline the runtime wakes the agent, even from hibernation or after a restart, and writes a summary from the warm cache. A message before the deadline cancels it, and a missed deadline is skipped. Idle compaction never falls back to a transcript. It is timed by each provider's documented cache lifetime, and an agent on a provider without a fixed lifetime is never compacted while idle.

The first turn after a pause pays for the whole prefix cold, and that is the largest cost of a personal agent. On Opus 5.5 with a 100k history, rewriting the prefix cold costs about $0.50. An idle compaction costs about $0.10 and leaves a rewrite of about $0.12, so it pays off if one user in four comes back. The floor, 100k tokens by default, and at most one idle compaction per pause are the explicit budget: afterwards the context sits below the floor until the conversation grows again. A cold idle compaction would pay for the whole prefix to save nothing, which is why it never uses a transcript. No request is ever sent only to keep a cache warm. Timing is per provider because cache lifetimes differ by orders of magnitude: five minutes, thirty minutes, hours, or no guarantee at all.

## A turn ends with an answer

When a turn reaches its last allowed model call, through its step limit or the shared tree budget, the model keeps its tools and is told to answer now. Any tool call it makes anyway gets an error result, and the turn ends with the text it wrote.

A turn that fails silently at its step limit leaves the user with nothing for the work already done. Removing the tools to force an answer would rewrite the start of the request, which loses the prompt cache and, on models that preserve thinking, invalidates earlier thinking blocks.

## Deferred tools run through a fixed bridge

Deferred tools are listed by name in the system prompt. The model finds one with `search_tools` and runs it with `call_tool`, so the declared tool list never changes during a conversation. The kernel applies the deferred tool's own approval, taint, concurrency and guardrail rules, and the history keeps the call exactly as the model sent it.

Adding a tool's definition when it is first needed would rewrite the start of every later request. That throws away the prompt cache and invalidates thinking blocks on models that check the history.

## Models are data

Providers, models, capabilities and prices come from a JSON catalog that users can layer and override. Only the three wire adapters are code.

New models appear every week. Adding one, or pointing at a local server with negotiated prices, shouldn't need a release.

## One protocol, thin SDKs

Non-Rust hosts talk to `borrild` over length-prefixed JSON-RPC on stdio or a private Unix socket. SDKs are thin clients with no runtime dependencies.

The runtime is written once in Rust. Re-implementing it per language would multiply bugs, while a single protocol keeps the behaviour identical everywhere. Stdio and owner-only sockets need no ports and no authentication, because the host is the only peer.

## The CLI runs agents defined in code

`borril run` and `borril repl` use the `Agent` a Python file defines, with no separate configuration format. `run` maps each turn outcome to a fixed exit status, and a session key with a database file names the same durable instance on every run. `borril doctor` takes the model catalog from the daemon and names credential variables without their values.

A second configuration format would drift from the code that hosts ship. Scripts and CI branch on the exit status, so a turn waiting for approval has to be distinguishable from a failure. The daemon merges `BORRIL_CONFIG` and `--models` into its catalog, so asking it keeps `doctor` truthful without a copy of the catalog in each SDK. Doctor output gets pasted into bug reports, so it must be safe to share.

## Behaviour is gated by deterministic replay

Regression tests replay scripted provider streams, and `borril-eval` grades the recorded trajectories. Live models are used for comparison runs, not as a gate.

Live models are slow, costly and nondeterministic, so a gate built on them either flakes or gets ignored. Scripted replay makes a regression in turn behaviour fail the same way every time.

## One agent by default

Delegation to subagents is available but bounded, and it isn't the default.

Controlled studies show multi-agent setups help on some decomposable tasks and hurt on sequential ones, often at several times the cost ([Kim et al.](https://arxiv.org/abs/2512.08296v3), [HarnessTax](https://arxiv.org/abs/2612.05657)). Wider fan-out should earn its place per workload with measured results.

## Subagents are durable instances

A subagent runs as its own instance. Its ID is derived from the parent instance, turn and tool call, and its record keeps the parent link, the task and the latest outcome. The record and the child's starting history are written before the child runs, so spawning again for the same call reattaches: a finished child returns its stored result and a stopped one continues with its history. Cancelling the parent's turn, stopping the child or restarting the daemon stops it with its history kept, and only an explicit discard deletes it, together with its own subagents. A running child keeps the template snapshot it was spawned with, and a resumed child loads the current one, like any instance that reloads. A parent gives its fan-out slot back while it waits on its own children. A spawn or resume call stays within the per-call tool timeout: a child still running when it expires is stopped, and the parent gets its ID to resume it.

Delegated work can take hours, and a harness that treats an interrupted worker as dead makes the user pay for it again. Running children on the same suspend, persist and resume primitive as chats and approvals gives them the same restart guarantees without a second engine. Deriving the ID from the tool call is what lets a repeated spawn find its child instead of starting a twin that repeats its side effects. A parent that held its slot while its children waited for one could leave a saturated tree waiting forever.
