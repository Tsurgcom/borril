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

The host application registers agents, tools, skills and hooks in code, and is the only peer of the daemon. Borril has no user-facing gateway, authentication, directory scanning or scheduler of its own.

Borril is a component inside a product, not a product. The host already knows who the user is, what they may do and what the authoritative data is. Duplicating that inside Borril would create a second source of truth and a second attack surface.

## The conversation log is append-only

History entries are never edited. Requests are projected in three layers: a static prefix per template version, an epoch snapshot frozen at hydration or compaction, and an append-only tail. Compaction moves a checkpoint forward and leaves older entries in place.

Provider prompt caches only pay off when the request prefix stays byte-identical, so anything that rewrites earlier context, even a timestamp, throws the cache away. Keeping old entries also keeps every turn auditable and replayable.

## The model never owns the truth

Memory has three lanes. Host truth is read-only data supplied by the application and sent as diffs. The core profile is a small typed record the model may patch within fixed bounds. The vault is searchable long-term history, recalled outside the conversation log.

A model that can write authoritative state will eventually write a hallucination into it. Bounded slots stop contradictions from piling up, and recall that sits outside the log stays out of the cached prefix.

## Untrusted input taints the instance

Once output from an untrusted tool enters the context, the instance stays tainted across turns and restarts. While it is tainted, memory writes are blocked and mutating tools need explicit approval. Subagents inherit the taint.

Prompt injection arrives through tool results. Taint is the simplest rule that stops injected text from acting through tools without blocking reads.

## Context is passed explicitly

The runtime passes an explicit context to every function. It uses no task-locals, thread-locals or ambient globals.

Task-local state is silently lost across `tokio::spawn`, and ambient state has leaked secrets and profiles between sessions in other harnesses. Explicit context makes data flow visible in the signatures.

## Two model roles and a fallback

A template has a primary model, an optional utility model for compaction and background review, and an optional fallback.

Harnesses that add a hidden model slot for every helper task become impossible to reason about for cost or behaviour. Any further model use belongs outside the kernel, in something that subscribes to events.

## Models are data

Providers, models, capabilities and prices come from a JSON catalog that users can layer and override. Only the three wire adapters are code.

New models appear every week. Adding one, or pointing at a local server with negotiated prices, shouldn't need a release.

## One protocol, thin SDKs

Non-Rust hosts talk to `borrild` over length-prefixed JSON-RPC on stdio or a private Unix socket. SDKs are thin clients with no runtime dependencies.

The runtime is written once in Rust. Re-implementing it per language would multiply bugs, while a single protocol keeps the behaviour identical everywhere. Stdio and owner-only sockets need no ports and no authentication, because the host is the only peer.

## Behaviour is gated by deterministic replay

Regression tests replay scripted provider streams, and `borril-eval` grades the recorded trajectories. Live models are used for comparison runs, not as a gate.

Live models are slow, costly and nondeterministic, so a gate built on them either flakes or gets ignored. Scripted replay makes a regression in turn behaviour fail the same way every time.

## One agent by default

Delegation to subagents is available but bounded, and it isn't the default.

Controlled studies show multi-agent setups help on some decomposable tasks and hurt on sequential ones, often at several times the cost ([Kim et al.](https://arxiv.org/abs/2512.08296v3), [HarnessTax](https://arxiv.org/abs/2612.05657)). Wider fan-out should earn its place per workload with measured results.
