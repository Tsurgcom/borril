# Design decisions

Each entry records one decision and its reason. The template is:

```markdown
## Title

**Decision.** What the system does and the rule it follows.

**Why.** The problem the rule solves and why the alternative is worse.

**Consequences.** Trade-offs, follow-on rules and limits worth knowing.

**Code.** Links to the implementation files that own the details.
```

Exact defaults, flags and tables live in code; this index and the topic files link to them instead of copying values that drift. Change a decision only when you can answer its reason, and update the entry and its links in the same change.

## [Kernel and turn rules](kernel.md)

The pure state machine, durable instances, limits, profiles and recovery gates.

- [A pure kernel decides; the runtime acts](kernel.md#a-pure-kernel-decides-the-runtime-acts)
- [Persist before execute, and fence every commit](kernel.md#persist-before-execute-and-fence-every-commit)
- [Registrations are immutable snapshots](kernel.md#registrations-are-immutable-snapshots)
- [The conversation log is append-only](kernel.md#the-conversation-log-is-append-only)
- [Undo moves a head](kernel.md#undo-moves-a-head)
- [Context is passed explicitly](kernel.md#context-is-passed-explicitly)
- [A turn ends with an answer](kernel.md#a-turn-ends-with-an-answer)
- [Two profiles: development and production](kernel.md#two-profiles-development-and-production)
- [A limit is unset, unlimited or a value](kernel.md#a-limit-is-unset-unlimited-or-a-value)
- [Spend caps count every model call of the turn tree](kernel.md#spend-caps-count-every-model-call-of-the-turn-tree)
- [Production refuses to start in a state it cannot keep](kernel.md#production-refuses-to-start-in-a-state-it-cannot-keep)
- [Behaviour is gated by deterministic replay](kernel.md#behaviour-is-gated-by-deterministic-replay)

## [Stores and persistence](stores.md)

The store contract, Postgres locking, write scaling, deletion and schema upgrades.

- [Every store capability is required, and one suite defines it](stores.md#every-store-capability-is-required-and-one-suite-defines-it)
- [Postgres keeps the fence in row locks](stores.md#postgres-keeps-the-fence-in-row-locks)
- [Writes scale with new data, and hibernated agents write nothing](stores.md#writes-scale-with-new-data-and-hibernated-agents-write-nothing)
- [SQLite commits share a sync](stores.md#sqlite-commits-share-a-sync)
- [Deleting a user's data stops everything first, then forgets in one transaction](stores.md#deleting-a-users-data-stops-everything-first-then-forgets-in-one-transaction)
- [A memory's ID belongs to the user who has it](stores.md#a-memorys-id-belongs-to-the-user-who-has-it)
- [Deleting an agent deletes its stored sessions, never its definition](stores.md#deleting-an-agent-deletes-its-stored-sessions-never-its-definition)
- [Schema upgrades are backed up, explicit in production, and never go backwards](stores.md#schema-upgrades-are-backed-up-explicit-in-production-and-never-go-backwards)
- [Management reads the database without its lock](stores.md#management-reads-the-database-without-its-lock)
- [Backends share decoding, not transactions or DDL](stores.md#backends-share-decoding-not-transactions-or-ddl)
- [Event seqs per instance id never go backwards, even across erasure](stores.md#event-seqs-per-instance-id-never-go-backwards-even-across-erasure)

## [Runtime](runtime.md)

Actors, schedules, proactive wakes, plugins, memory, busy messages, commands and subagents.

- [One instance per user or scope, as a virtual actor](runtime.md#one-instance-per-user-or-scope-as-a-virtual-actor)
- [The host owns users and policy](runtime.md#the-host-owns-users-and-policy)
- [Durable agents are named by the developer](runtime.md#durable-agents-are-named-by-the-developer)
- [Agents keep their own schedules](runtime.md#agents-keep-their-own-schedules)
- [Agents know the time from their history](runtime.md#agents-know-the-time-from-their-history)
- [Replies nobody asked for reach the host from the store](runtime.md#replies-nobody-asked-for-reach-the-host-from-the-store)
- [Proactive wakes end silently unless the agent acts](runtime.md#proactive-wakes-end-silently-unless-the-agent-acts)
- [Plugins are loaded once and enabled per template](runtime.md#plugins-are-loaded-once-and-enabled-per-template)
- [One agent by default](runtime.md#one-agent-by-default)
- [Subagents are durable instances](runtime.md#subagents-are-durable-instances)
- [The model never owns the truth](runtime.md#the-model-never-owns-the-truth)
- [Messages that arrive while the agent is busy](runtime.md#messages-that-arrive-while-the-agent-is-busy)
- [Slash commands are a per-template registry, recognised only where the host says so](runtime.md#slash-commands-are-a-per-template-registry-recognised-only-where-the-host-says-so)
- [Sessions get an opt-in store-backed notebook](runtime.md#sessions-get-an-opt-in-store-backed-notebook)
- [Event channels hold only unread events](runtime.md#event-channels-hold-only-unread-events)
- [A turn has ended only when the store says so](runtime.md#a-turn-has-ended-only-when-the-store-says-so)
- [A request is stored or refused, and recovery serves every session](runtime.md#a-request-is-stored-or-refused-and-recovery-serves-every-session)
- [A receipt settles a call that was cut off](runtime.md#a-receipt-settles-a-call-that-was-cut-off)
- [Blocked and ready are worked out, not stored](runtime.md#blocked-and-ready-are-worked-out-not-stored)

## [Permissions](permissions.md)

Review independence, modes, plan mode, dialogs, rules and the shell floor.

- [Permission never depends on what the conversation read](permissions.md#permission-never-depends-on-what-the-conversation-read)
- [Permission modes](permissions.md#permission-modes)
- [A call is checked again right before it runs](permissions.md#a-call-is-checked-again-right-before-it-runs)
- [Plan mode changes nothing, and only a person ends it](permissions.md#plan-mode-changes-nothing-and-only-a-person-ends-it)
- [Questions to a person are dialogs: one shape, two paths](permissions.md#questions-to-a-person-are-dialogs-one-shape-two-paths)
- [Permission rules match tools by their arguments](permissions.md#permission-rules-match-tools-by-their-arguments)
- [Known-safe shell commands skip the judge, and a fixed floor always asks](permissions.md#known-safe-shell-commands-skip-the-judge-and-a-fixed-floor-always-asks)

## [Secrets, sandbox and coding tools](secrets-and-sandbox.md)

Credential masking, secret-flow checks, sandboxed commands, project tools and checkpoints.

- [The model never sees a credential's value](secrets-and-sandbox.md#the-model-never-sees-a-credentials-value)
- [A secret read stays on the machine unless a person sends it](secrets-and-sandbox.md#a-secret-read-stays-on-the-machine-unless-a-person-sends-it)
- [The `borril` CLI keeps provider keys out of every environment](secrets-and-sandbox.md#the-borril-cli-keeps-provider-keys-out-of-every-environment)
- [Sandboxed commands run under limits and workspaces expire](secrets-and-sandbox.md#sandboxed-commands-run-under-limits-and-workspaces-expire)
- [Project tools work on the host, bound to a root](secrets-and-sandbox.md#project-tools-work-on-the-host-bound-to-a-root)
- [File checkpoints are restored only when asked](secrets-and-sandbox.md#file-checkpoints-are-restored-only-when-asked)
- [Python runs in a pure-Rust interpreter with no host access](secrets-and-sandbox.md#python-runs-in-a-pure-rust-interpreter-with-no-host-access)
- [Each Python call runs in a killable worker process](secrets-and-sandbox.md#each-python-call-runs-in-a-killable-worker-process)
- [macOS uses Seatbelt for project commands and has no `sandbox` plugin](secrets-and-sandbox.md#macos-uses-seatbelt-for-project-commands-and-has-no-sandbox-plugin)
- [macOS binaries are built and tested on hosted Macs](secrets-and-sandbox.md#macos-binaries-are-built-and-tested-on-hosted-macs)

## [Prompts and tools](tools-and-prompts.md)

The layered prompt, tool timeouts, details, streamed arguments, deferred tools, web and MCP.

- [Every agent gets a layered built-in prompt](tools-and-prompts.md#every-agent-gets-a-layered-built-in-prompt)
- [A tool may declare its own timeout](tools-and-prompts.md#a-tool-may-declare-its-own-timeout)
- [Tool details are display data the model never sees](tools-and-prompts.md#tool-details-are-display-data-the-model-never-sees)
- [Tool arguments stream as display data](tools-and-prompts.md#tool-arguments-stream-as-display-data)
- [Deferred tools run through a fixed bridge](tools-and-prompts.md#deferred-tools-run-through-a-fixed-bridge)
- [Web tools](tools-and-prompts.md#web-tools)
- [MCP servers are connected tools, untrusted by default](tools-and-prompts.md#mcp-servers-are-connected-tools-untrusted-by-default)
- [Wire projection renders multiline tool results as plain text](tools-and-prompts.md#wire-projection-renders-multiline-tool-results-as-plain-text)
- [Dedicated revision-guarded `edit_lines`, compact non-strict schemas, `view_image`, and noise stripping](tools-and-prompts.md#dedicated-revision-guarded-edit_lines-compact-non-strict-schemas-view_image-and-noise-stripping)

## [Models and context](models-and-context.md)

Catalog data, model roles, model switching, compaction and idle compaction.

- [Models are data](models-and-context.md#models-are-data)
- [Two model roles and a fallback](models-and-context.md#two-model-roles-and-a-fallback)
- [The host or the user switches a conversation's model](models-and-context.md#the-host-or-the-user-switches-a-conversations-model)
- [Compaction starts before the context fills](models-and-context.md#compaction-starts-before-the-context-fills)
- [Idle agents are compacted before their cache expires](models-and-context.md#idle-agents-are-compacted-before-their-cache-expires)
- [Staged recoverable compaction](models-and-context.md#staged-recoverable-compaction)
- [Identical read-only observations deduplicate append-only](models-and-context.md#identical-read-only-observations-deduplicate-append-only)

## [Ownership and protocol](protocol.md)

One owner with many terminals, the JSON-RPC protocol, the Python and TypeScript SDKs, and live versus durable events.

- [One owner, many terminals](protocol.md#one-owner-many-terminals)
- [Worker processes host an agent together only as a named pool](protocol.md#worker-processes-host-an-agent-together-only-as-a-named-pool)
- [One protocol, thin SDKs](protocol.md#one-protocol-thin-sdks)
- [TCP needs TLS and a token](protocol.md#tcp-needs-tls-and-a-token)
- [The TypeScript SDK mirrors the Python SDK, and CI checks it](protocol.md#the-typescript-sdk-mirrors-the-python-sdk-and-ci-checks-it)
- [TypeScript tools state a schema](protocol.md#typescript-tools-state-a-schema)
- [The SDK packages carry their own daemon](protocol.md#the-sdk-packages-carry-their-own-daemon)
- [Node checks who owns the socket, not who answers](protocol.md#node-checks-who-owns-the-socket-not-who-answers)
- [The private daemon runs in its own session](protocol.md#the-private-daemon-runs-in-its-own-session)
- [Old protocol versions are dropped, not emulated](protocol.md#old-protocol-versions-are-dropped-not-emulated)
- [SDKs share defaults, except the default port name](protocol.md#sdks-share-defaults-except-the-default-port-name)
- [Live events are ephemeral; outcomes replay](protocol.md#live-events-are-ephemeral-outcomes-replay)
- [Each request names the person it acts for](protocol.md#each-request-names-the-person-it-acts-for)
- [A connection never adopts the principal of the request that opened it](protocol.md#a-connection-never-adopts-the-principal-of-the-request-that-opened-it)
- [A tool result keeps its meaning or says that the tool ran](protocol.md#a-tool-result-keeps-its-meaning-or-says-that-the-tool-ran)
- [A connection may be scoped to keys](protocol.md#a-connection-may-be-scoped-to-keys)
- [A client token is a stored grant for one session](protocol.md#a-client-token-is-a-stored-grant-for-one-session)
- [A turn's events go where the request says, and say whether they are stored](protocol.md#a-turns-events-go-where-the-request-says-and-say-whether-they-are-stored)
- [Overload is its own retryable error, and the limit is the operator's](protocol.md#overload-is-its-own-retryable-error-and-the-limit-is-the-operators)
- [Two live layers for two audiences, and stored events speak the notification vocabulary](protocol.md#two-live-layers-for-two-audiences-and-stored-events-speak-the-notification-vocabulary)
- [A cursor that cannot be served is refused, never echoed](protocol.md#a-cursor-that-cannot-be-served-is-refused-never-echoed)

## [CLI and terminal](cli.md)

The native CLI, one-turn JSON lines, the split between the runtime and the agent's language, and terminal rendering.

- [The CLI runs agents defined in code](cli.md#the-cli-runs-agents-defined-in-code)
- [The `borril` command is one native binary with a strict parser](cli.md#the-borril-command-is-one-native-binary-with-a-strict-parser)
- [One-turn commands stream JSON lines in the wire's event shape](cli.md#one-turn-commands-stream-json-lines-in-the-wires-event-shape)
- [The terminal runs the runtime, and Python or Node only hosts the agent](cli.md#the-terminal-runs-the-runtime-and-python-or-node-only-hosts-the-agent)
- [The terminal draws full screen, in frames](cli.md#the-terminal-draws-full-screen-in-frames)
- [The terminal has named themes and width-budgeted chrome](cli.md#the-terminal-has-named-themes-and-width-budgeted-chrome)
- [Providers are connected from the terminal, not exported](cli.md#providers-are-connected-from-the-terminal-not-exported)
- [`borril chat` is the personal preset with no file](cli.md#borril-chat-is-the-personal-preset-with-no-file)
- [In the CLI an agent is a definition and a user](cli.md#in-the-cli-an-agent-is-a-definition-and-a-user)

## [The coding agent](agent.md)

The `borril-agent` crate and its extensions, commands, skills and hooks.

- [`borril agent` is a coding agent defined in its own crate](agent.md#borril-agent-is-a-coding-agent-defined-in-its-own-crate)
- [The agent loads commands, skills and hooks from the user and the project, and trusts only the user](agent.md#the-agent-loads-commands-skills-and-hooks-from-the-user-and-the-project-and-trusts-only-the-user)
- [The agent cannot change the project's `.borril` folder, and the trust dialog flags hooks that run files outside it](agent.md#the-agent-cannot-change-the-projects-borril-folder-and-the-trust-dialog-flags-hooks-that-run-files-outside-it)

## [CI and releases](ci.md)

What each branch is for, and which machines run which jobs.

- [One trunk and one release branch](ci.md#one-trunk-and-one-release-branch)
- [Everything runs on hosted runners while the repository is public](ci.md#everything-runs-on-hosted-runners-while-the-repository-is-public)
- [Nightly tags are pre-releases of the next patch](ci.md#nightly-tags-are-pre-releases-of-the-next-patch)
