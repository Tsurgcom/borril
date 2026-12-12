# Developer presets and context lifecycle

Borril is an industrial harness for developers building agent products. The public interfaces should make ordinary configurations short and let developers replace policies, tools, models, stores and execution environments independently. The host application owns what its users see. Superstudy users get one learning agent without choosing a preset or managing an execution environment.

## Presets

| Setting | Personal | Work |
| --- | --- | --- |
| Instance identity | A stable, opaque host-assigned key per user. Persist history and approved memory across visits. | A task or session key. Persist enough state to resume an interrupted task. Apply a shorter, application-configured retention policy after completion. |
| Memory | Bounded instance-local vault recall. Host controls what it stores. Add provenance, consent, deletion/export and conflict handling before turning on learned memory writes in a managed product. | Use the task workspace, inputs, verified state and artifacts. Cross-session personalization requires an explicit host decision. |
| Context | Keep a warm prefix during active use. Consider a budgeted, cache-aware idle seal when eligible. Rehydrate exact references and verified state when the user returns. | Compact at the selected model's usable context budget or at explicit handoff points. Prefer cheap local checkpointing at idle. |
| Tools and workers | Start with no tool grants. Register product-specific capabilities and authorize calls through the host. | Start with no tool grants. Add workspace operations and child jobs as the application needs them. |
| Environment | In-process or daemon-backed hosted tools. | In-process or daemon-backed hosted tools, with opt-in sandbox or desktop workers. |

Rust exposes `AgentDef::personal` and `AgentDef::work` now. They use distinct Markdown prompts, accept the normal builder overrides and grant no tools or subagents. Personal enables existing instance-local vault recall. Neither constructor creates a durable store by itself. A reusable personal deployment needs a persistent store and a stable host-managed instance key. The idle seal, configurable retention defaults, Python preset parity and environment selection below are planned. [Rust builder examples](../../borril/crates/borril-runtime/agent-definition.md)

## Cache-aware compaction

1. **Project within the current model's limits.** Compute usable input budget from the selected model, tool and instruction overhead, output reserve, and observed usage. Re-evaluate after model changes and on resume. Honor the lowest hard limit along the active request path. Hard pressure bypasses idle scheduling.
2. **Keep the source history and the active projection distinct.** Save typed task and application state, evidence handles, and tool-call/result boundaries independently. Elide or bound older observations first while preserving evidence IDs and retention policy. Summarize selectively when measured benefits justify it. Keep a bounded verbatim tail and expose authorized retrieval of retained records. Model-generated summaries cannot create approvals, overwrite host truth, or promote retrieved material to instructions.
3. **Use provider-specific cache timing.** Record the model, policy, stable prefix digest, and request start associated with observed cache use. Where the provider exposes a supported timing policy, calculate a best-effort eligibility deadline from the applicable cache window and a configurable safety margin. Anthropic measures TTL from the start of the qualifying request. OpenAI has cache settings that vary by model family, with different refresh and billing semantics. A cache billing window does not guarantee a warm physical cache. [Anthropic caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching) · [OpenAI caching](https://developers.openai.com/api/docs/guides/prompt-caching)
4. **Schedule personal maintenance only when justified.** For a dirty, idle personal instance with a supported cache policy, schedule an eligible seal shortly before the estimated expiry. Require a minimum amount of useful work and an explicit maintenance budget. For an unknown or expired window, an approaching user turn, or a missed budget, use deterministic checkpointing or compact on the next turn. A claim keyed by instance, history version and policy prevents duplicate work after restart. Compare-and-swap prevents stale output from replacing a newer projection. Idle work stays bounded and yields to interactive work. Never issue a provider request solely to keep an idle cache warm.
5. **Evaluate fidelity and cost together.** Compare no compaction, mechanical elision, summary fallback and cache-aware idle sealing across model families. Use a fake clock to exercise early and missed deadlines, overlapping turns, restarts, cache-policy changes and fallback to a smaller model. Report verified task success, exact fact and artifact retention, cached input, total maintenance spend, resume latency, and duplicate seals. Require a positive cost or latency result at equivalent quality before enabling billable idle sealing by default.

## Prompts and extension surface

Keep default prompts short, versioned, and stored in Markdown. They state how the agent uses evidence, tools and verification. Application instructions supply the domain behavior. Provide the fully resolved prompt manifest, ordered tool declarations, model settings and policy hash for debugging. Pin these in an eval so a prompt revision can be compared against the current preset across multiple model families. Judge personal prompts on factual continuity, the handling of stale memories and unnecessary actions. Judge work prompts on verified completion, tool cost, handoff quality and accurate reporting of blockers. [Personal prompt](../../borril/crates/borril-runtime/prompts/personal.md) · [Work prompt](../../borril/crates/borril-runtime/prompts/work.md)

Developers should be able to select a preset in one call, override individual defaults, or build a custom definition from the same typed APIs. Advanced integrations get provider adapters, tool registration, event streams, stores, verifiers and policy hooks. Check Rust, Python and the daemon against the same resolved preset contract. Add a template export or `doctor` view that shows the effective options without exposing secrets.

## Superstudy reference integration

Superstudy authenticates the learner, maps the tenant and learner identity to one opaque Borril personal instance key, and supplies current learning state as host truth. The learner sees one conversation, with no separate agent configuration. The host grants only narrow learning operations and verifies updates through its existing application logic. Learner files, memories, approval decisions and artifacts stay scoped to that user. Background jobs may run beneath the same agent identity while each turn or job retains its own trace and budget.

Ship an integration fixture covering first conversation, return after runtime restart, updated mastery supplied by the host, references to a remembered preference, and reset/export. Assert that deleting a learner's data removes recall and relevant stored artifacts per the application retention contract. The first integration uses the host application's existing environment and does not provision a desktop or VM per learner.

## Optional execution environments

Expose a single preset selector in config or code. The following is the proposed config surface. Unspecified workspace roots, permissions, filesystem lifetime, network and resource budgets resolve from application defaults that the developer can inspect and override.

```toml
[agent.execution]
sandbox = true
```

A later `desktop = true` selects a desktop-capable isolated worker and implies sandbox execution. Both options use the same execution backend contract for leasing, cancellation, snapshots, tool grants and artifact access. An explicitly requested environment that cannot be provisioned returns an actionable failure. The initial worker allocates only on demand, enforces granted roots and resource limits, and exits or hibernates on a bounded lease. Desktop images and display streaming can be added independently through the backend. Release gates cover file boundaries, persistence, cancellation, stale leases, capacity and cleanup.
