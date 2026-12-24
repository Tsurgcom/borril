# Changelog

Notable changes to Borril, grouped by what they mean for you. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Before 1.0, a minor release (`0.x.0`) can include breaking changes; they are listed under **Changed** or **Removed**. [Releases and stability](https://borril.com/docs/reference/releases) explains what is versioned.

## [Unreleased]

### Security

- Long command output is masked before it is cut. A cut inside a long last line without a line break at its end, such as a JSON response, could drop what marks a value as a secret, such as the start of a URL or the name before a password, and show the rest of the value to the model. The live progress of a command and `bash_output` had the same gap inside very long lines. `bash_output` now shows a line once it has ended.

### Added

- A tool can record a receipt right after an effect that must not happen twice, with `await ctx.receipt(value)` in Python and TypeScript and `cx.receipt(value).await?` in Rust. If the call is then cut off by a crash, a timeout, a lost connection or a cancelled turn, the model gets the receipt as its result and the turn goes on, instead of ending with `RecoveryRequired`. If the turn ends in an error first, the next turn finds the receipt in the history. Needs protocol `0.19` (`tool.receipt`); the store moves to schema 23.
- `inspect` says why a session's stored messages don't run, in `blocked`, and how many wait, in `pending_messages` (`pendingMessages` in TypeScript). `daemon.stats` counts such sessions by agent and reason, and `borrild` logs a warning for each.
- `borrild health --ready` exits 0 once the daemon can serve its agents: its stored work is recovered, an agent is registered, and no agent misses a tool or a gate. `daemon.stats` has the same answer in `ready` and `not_ready`.
- Client tokens, each limited to one session: `session.client_token()` issues one and `session.revoke_client_tokens()` revokes them (`clientToken()` and `revokeClientTokens()` in TypeScript, `issue_client_token` in Rust). A token allows reading, sending or approving, expires after 15 minutes unless you say otherwise, and is stored only as a hash. No interface of `borrild` accepts one yet; a Rust host can check one with `client_grant`.
- `max_per_file` on `grep`, for project files and the notebook, caps the matching lines of each file in `content` mode, so that one noisy file can't hide the matches in others. `capped_files` in the result names the files with more.
- `output_path` on `spawn_subagent` and `resume_subagent`, for an agent with a notebook: the subagent's full reply is saved to the notebook, and the agent gets its path, revision, size and a short preview. Permission rules on the tool that writes the notebook apply to that path. In Rust, a `FileRoot` whose tool isn't called `write` names it with `write_tool`.
- `ModelPricing` takes prices for long prompts and for tokens cached for an hour: `long_prompt` and `cache_write_1h_per_mtok_usd` in Python, `longPrompt` and `cacheWrite1hPerMtokUsd` in TypeScript. In a model catalog they are `long_prompt` and `cache_write_1h`. `Usage` reports the tokens cached for an hour.

### Changed

- provider-soup no longer drops what it can't convert between API formats without a word. A setting or tool the answer depends on, such as `logprobs` or Anthropic's web search, is refused with an error that names it. Any other setting is left out, earlier results of a provider's own tools become text, and the `x-provider-soup-changed` header names both.
- Idempotency keys that start with `sched:` or `proactive:` belong to schedules and proactive checks. The daemon refuses a message sent under one, so it can't be taken for a schedule's firing. Rename such keys if your app uses them.
- Rust: `BorrilStore` has five new required methods for client tokens: `insert_client_token`, `client_token`, `live_client_tokens`, `list_client_tokens` and `revoke_client_tokens`. `InstanceExport` has a new public field, `client_tokens`, and `GcStats` has `client_tokens_deleted`.
- Rust: a store of your own needs three more methods, `list_own_leases_page`, `put_tool_receipt_fenced` and `load_tool_receipts`, and `reap_orphaned_leases` takes a `limit`. `HydratedInstance` has a new public field, `receipts`, and `InstanceExport` has `tool_receipts`. `commit_turn_fenced` must keep the receipts of calls that have no stored result.
- Rust: `ToolBatchOptions` has two new public fields, `started` and `fatal_ends_turn`, and `run_instance_actor` is no longer public; start agents through `BorrilRuntime`. If you drive `borril-kernel` yourself, handle `Effect::StopToolBatch` and answer it with `KernelEvent::CallsStopped`.
- What `read` and `grep` return from a notebook, and `read_file` from a sandbox, is marked untrusted, as project files already were.
- `BorrilStore` in Rust has a new required method, `notebook_delete_if_rev`, and refuses notebook writes for a session that is being deleted. The conformance suite checks both.
- Starting or resuming a subagent may take 30 minutes (`max_tool_timeout` in Rust) instead of the 30 seconds of an ordinary tool. A `tool_timeout` above `max_tool_timeout` now raises it.
- A line that a command prints many times in a row is shown to the model once, followed by `[repeated N more times]`, in `bash` and `bash_output`.
- `NotebookGrep` in Rust has a new field, `max_per_file`.
- In Rust, `borril_kernel::Decision` has two new variants, `AskSave` and `DenySave`, and `PermissionSettings` has a new field, `saves`. A `match` without a wildcard arm and a struct literal without `..` need them.
- Rust: `EntryMetadata` has a new public field, `carried`, for what a compaction keeps of the messages it dropped. Code that builds the struct field by field needs it.
- Rust: `ProviderCapabilities` has a new field, `extended_cache_ttl_secs`, for how long a provider keeps a prompt when asked for its longer cache lifetime. Code that builds the struct field by field needs it.
- Rust: `TurnFinished` in `AgentEvent` and `HostEvent` has a new field, `cost`, and `BorrilStore::commit_turn_fenced` takes the cost to store with it.
- Rust: the OpenAI Responses adapter no longer sends `prompt_cache_retention: "24h"` when a host asks for `CacheRetention::Extended`. GPT-5.6 and later replaced that parameter. For an older model, set it in `extra_body`.
- Compaction between turns first replaces old tool results with stubs that `read_artifact` can expand, as compaction inside a turn already did, and asks a model for a summary only when that doesn't free enough. This covers background and idle compaction, and a request to compact without instructions, for agents that have `read_artifact`. Other agents get a summary.
- Rust: `TokenUsage` has the new field `cache_write_1h_tokens`, `ModelPricing` has `cache_write_1h_per_mtok_usd` and `long_prompt`, and `PricingPatch` has `long_prompt`. A store you wrote yourself fills in `HydratedInstance::last_model_call`, which replaces `last_active_at_ms`. `run_cached_compaction` returns what a failed attempt used beside its error.

### Fixed

- Agents and subagents that write to one notebook document at the same time no longer overwrite each other's text. A document that changes while it is being moved is kept.
- `/notebook pin` and `/notebook unpin` keep what the agent writes to the document at the same moment.
- A notebook write by the agent, or an upload by your app, that is still under way when its session is deleted no longer survives the deletion. One case is left: when several processes share a PostgreSQL database, an upload through one of them that lands just after another has deleted the session is kept.
- Notebook text with a NUL character is refused with an error instead of failing the turn on PostgreSQL, and a message sent to a running turn may contain one.
- provider-soup passes on the status of an error that a provider sends inside a successful answer, such as 401, instead of 502, which clients retry. An empty `error` beside an answer no longer counts as one.
- provider-soup no longer asks for the same page of a model list again and again when a provider ignores the page it was asked for.
- A `borril-eval` run record holds the whole history of a long run, instead of its first 500 entries.
- In Rust, an output token limit set by a `before_provider_request` hook is kept when several hooks or plugins run together.
- `borril connect` points out a base URL that is missing its path, such as `/v1`, and `borril run` and `borril repl` no longer suggest `BORRIL_MODEL`, which only the built-in agents read.
- A turn cut off by a full disk or a database outage is recovered when the store works again, as after a crash. It used to be reported as failed without being stored, keep its session blocked for up to a minute and then run again.
- An answer to an approval that could not be stored can be given again, instead of being refused as already answered until a restart. One sent just as the turn suspends is no longer lost.
- On Postgres, a connection that breaks while a commit is being answered no longer applies the change twice. It could record an answer twice, fail the request, or leave a message unanswered.
- One stored entry that can't be read no longer keeps `borrild` from starting or other sessions from recovering. Its own turn ends with `RecoveryRequired`.
- After a crash on Postgres, a message to a session the dead daemon still leases is stored and answered once the lease ends, instead of failing with `-32002`. Other requests to that session fail with `-32009` and `retry_after_ms`, and the SDKs retry them.
- A deny rule, plan mode or a stricter tool permission set while a turn runs also stops calls that were already waiting behind another call. They used to run under the permissions their step started with.
- A stream whose next events were pruned before it received them ends with a `BorrilRpcError` of code `CURSOR_EXPIRED_CODE` in Python and TypeScript. It used to skip the events, or to go silent.
- A session no longer stays locked until a restart when the request that was loading it is dropped halfway, or when its stored state can't be read. The second is reported as blocked, and the session runs once its state is readable.
- When the host dies during a tool call, or the call times out or is cancelled, the model is told that the call may already have run. It used to read like a plain failure, so the model could repeat a payment or an email.
- An async Python tool whose call times out or is cancelled can finish what it awaits in `finally` or `except`. The cleanup used to be cancelled as well.
- `run` and `stream` in Rust follow a turn that is recovered while they wait, instead of ending without an outcome.
- A session with stored messages that can't be loaded is reported as blocked and logged. Its messages used to be retried every second without a sign.
- After a restart, an interrupted tool call is no longer taken as answered because an earlier call had the same ID, which some providers reuse. The turn went on without `RecoveryRequired` and without the call's result.
- A steer or a notice that arrives after a restart, before the results of the interrupted tool calls, is added after them. It used to come between a call and its result, which providers refuse.
- The published `borril` skill (`skills/borril/SKILL.md`) fits under Borril's own 16 KiB `MAX_SKILL_BYTES` limit again, so `borril agent` and the SDKs can load it directly.
- Sandboxed `bash` commands point `npm_config_cache` at a writable directory inside `/tmp/borril-sandbox` unless it is already in a writable path, so `npm` and `npx` work without failing on a read-only `~/.npm`, and the coding plugin prompt notes that `/tmp` is not shared between commands.
- In the CLI, a terminal opened after a turn ended with `RecoveryRequired` says so also when a proactive check failed since.
- A live `file.sent`, `proactive_check.failed` or turn ending always carries its own stored `event_seq`, and a subscriber gets it once. Many files sent in one turn could give the turn's end the position of another event, so a client that resumed there missed events. `durable-event.schema.json` now describes `file.sent`.
- Cancelling a queued message no longer cancels the hooks of the turn that runs before it, and whoever follows the queued message gets `turn.failed` with `Cancelled` instead of waiting for a turn that never starts.
- Following a turn that waited for an approval and was answered goes on to its real end. It used to stop at the old suspension, or wait forever when it was followed again by its idempotency key.
- `api_key` works for `llama_cpp` and `ollama` providers registered by an app, which ignored it. In the CLI, `api_key_env` works for `openai_chat`, `gemini`, `deepseek` and `openrouter` providers. A provider of those four kinds is refused when its variable holds no key, instead of failing at the first model call.
- In a host pool, a call to a tool that only a stopped worker had fails with an error that says so, instead of going to a worker without the tool.
- Text deltas no longer overtake the event sent just before them, such as a `stream.reset`.
- A page that opens in the middle of a turn no longer sees the unchecked draft of a port that holds drafts back until a gate passes, text already in the history, or text that a retried model call replaces.
- After an automatic reconnect during a turn, `subscribe_stream` / `subscribeStream` yields a new `instance.subscribed` with `snapshot`, and a `stream.gap` without it. Text written while disconnected used to be missing without a sign.
- `inspect` no longer reports a session that is just hibernating as unloaded but still `active`.
- A TCP connection that opens but gets no TLS handshake, for example from a load balancer with no daemon behind it, fails after `rpc_timeout` (`rpcTimeoutMs`) with a timeout error. The TypeScript SDK waited forever, in a reconnect too, and Python for a minute.
- Python: cancelling `connect()`, for example with `asyncio.wait_for`, or cancelling `async with BorrilClient.local()` while it connects, stops the private `borrild` it had started. `close()` during a `connect()` ends that connect.
- Python: a `before_provider_request` hook may return `extra_headers` as a dictionary, as in TypeScript. The daemon took only pairs and otherwise dropped every override of the hook without a word. It now logs a warning when it can't read the result of this hook, `on_yield` or `before_compact`.
- TypeScript: `s.integer` refuses an integer beyond 2^53 - 1, and the model is told why. Such a number reached the tool rounded, so a call could change another row than the one the model named. Use `s.string` for larger IDs.
- A reconnect repeats the last `register_hooks` (`registerHooks`) call, with its hook list, timeouts and failure policies. It registered every hook with the defaults again.
- `upsert_template` and `register_template` (`upsertTemplate` and `registerTemplate`) register a tool given as an object when another one holds its name. The new tool was ignored without an error and the old one kept running. If an agent on the client has a different tool of that name, the call is an error. A template added before connecting registers the tools it is given as objects too, instead of being rejected.
- A request that waits for a lost connection to come back fails at its own timeout, with `BorrilConnectionLost` and a message that it was not sent. It waited for as long as the reconnect took and then claimed to have had no reply.
- Python: two agents on one client may both use the same bound method, such as `db.lookup`, as a tool. The second agent was refused.
- Python: a tool parameter typed as a `Literal` of `Enum` members, such as `Literal[Color.RED]`, works: the model sees the values and the tool gets the member. `Literal[1]` no longer accepts `true`.
- Python: requests held back by the daemon's limit on requests in flight are sent after a reconnect, as in TypeScript. They failed with "BorrilClient is not connected".
- Command output that ends in a very long line, up to 1 MiB, shows both ends of that line instead of nothing, and is no longer cut inside a character. A longer line is replaced by a note with its size.
- An unfinished terminal escape sequence no longer hides the rest of a command's output.
- `glob` returns the newest 1000 files instead of the first 1000 it found, stops after 20 seconds in a very large tree and says that the list is truncated, and `grep` says when it skipped text files over 16 MiB.
- In `auto` mode, the judge still knows what the user asked for after a long turn was compacted. It used to be told that the user had asked for nothing, so it refused or escalated calls the user wanted, and a call that needed a person was refused as if nobody were there.
- A long turn that was compacted and then interrupted by a restart continues where it was. The user's message used to be added a second time, and the agent started the task again.
- On a model with a small window, such as a local model or a smaller fallback, compaction keeps less recent history, so it frees enough room for the turn to go on. With the default settings, a 32,000-token model used to stop with a context overflow.
- A context overflow is compacted once even when an earlier compaction in the same turn didn't help.
- A summary no longer resends a whole conversation at full price to a model that never read it, as could happen after a failover, or after a restart that followed a model switch. It uses a capped transcript instead.
- An agent with typed output is no longer compacted while idle, and its other summaries use a transcript. Its output schema is part of the cached prompt, so these summaries paid full price for the whole history.
- A user over the daily spend cap no longer pays for summaries written between turns or for background reviews. They ran after the cap was reached.
- A summary attempt or background review that failed after the model had started to answer now counts in the traces and toward spend caps.
- A summary inside a turn reserves spend at the price of the dearer model when the agent's utility model costs more than the model it runs on. It could go over the turn's cap.
- A proactive check that fails, is cut off or is cancelled counts what it used in the traces and toward the daily spend cap.
- Background review saves memories for agents with typed output. It used to be held to the agent's output schema, so nothing was ever saved. The review of such an agent can't reuse the conversation's prompt cache, so it pays the full input price for the history.
- `prompt_cache_expires_at_ms` is empty after a switch to another model, which has nothing cached yet.
- The context estimate no longer counts the last reply twice, so a conversation with long replies is not compacted too early and its reported context size is right.
- Requests with a long prompt are priced at the higher rate the provider charges for them: over 100,000 tokens on Claude Haiku 5.5, over 272,000 on most GPT models and over 200,000 on Gemini 3.1 Pro. They were counted at the normal rate, up to five times too low, in spend limits and traces. This includes the same models on OpenRouter, and through provider-soup when it says that long prompts cost more.
- The `cost` of a finished turn is what its calls cost, each priced on its own: long prompts, cache writes, calls to a fallback model, subagents, the permission judge, web searches and compaction. It used to be an estimate from the turn's summed tokens at the main model's normal price, up to five times too low. The SDKs, `borril run --json` and Rust's `TurnResult` report the same figure, also for a turn that waited for an approval.
- Tokens that OpenAI models write to the prompt cache are counted and priced as cache writes instead of plain input.
- A background or idle summary stops when the tool results it would remove can't be stored. They used to disappear from the context with no way to read them again.
- Compaction inside a turn writes a summary for an agent without `read_artifact`, which can't read old tool results back. It shortens them to previews only when no summary could make room, and the previews no longer mention the tool.
- Compaction never replaces a tool result that has images or files with a stub, because `read_artifact` returns only text.

## [0.4.1] - 2026-12-24

### Security

- `borril agent`, and any tool with a shell policy, ask about shell commands that ran unasked: `git config` calls that change a setting, paths outside the project after a `cd` that may not have worked, a download piped into a shell on the next line, and a redirect to a file whose name starts with a digit. An allow rule such as `bash(echo *)` no longer covers a second command that quoting hid. This matters most where commands run without the sandbox, as on macOS or with `--no-sandbox`.
- Deny rules and the commands that always ask, such as `git push`, are recognised after quoted text or a here-document that contains an apostrophe, next to an input redirect, in a script given to `bash -c` after more options, such as `bash -ceuo pipefail '...'`, in every `-exec` of `find`, and in the command of a `trap`. They were missed there.
- A deny or ask rule for some of a folder's files, such as `read(**/*.pem)=deny`, applies to `cat certs/*` too. The coding plugin already refused those files.
- `git remote show` and a `printf` that sets a variable ask. The first contacts the remote's address.
- A long or deeply nested shell command can't block the daemon while its permissions are checked.
- The coding plugin's `bash` runs commands without `CDPATH` and the shell option `cdable_vars`, so `cd` goes to the folder that was checked.
- `borril run`, `borril repl` and an `agent.repl()` that opens the native terminal run the hooks registered on `agent.client`. Both SDKs dropped them there, with the gates, tools, providers, prices and callbacks added to the client, so a `before_tool` hook that denies a call in your app did not stop it.
- A hook added to a connected client applies to agents started on it afterwards, and after a reconnect hooks reach the daemon before any agent does.
- Arguments changed while approving a call (`ResumeDecision.edit`) go through the `before_tool` hooks, and a secret they would send off the machine is asked about. Deny rules and plan mode already applied to them.
- Storing a memory (`vault_insert`, `vaultInsert`, `vault.insert`) under an ID that another user's memory has is an error. It used to delete the other user's memory. The same ID for the same user still replaces the entry.
- On SQLite, replacing a memory removes its old words from the search index. They stayed there even after the user was deleted. The first start after the upgrade rebuilds the index once.
- TypeScript: two agents on one client whose tools share a name but are different instances of a class are refused, as in Python. All calls ran on the instance registered last, so one customer's agent could read with another's. Give the tools different names.
- `borril connect`, `/connect` and the first run hide a provider key from the moment they ask for it. A key pasted at once could show on the screen and be lost.
- Known limits of the approval checks: when you approve a call because a `before_tool` hook asked, a secret in its arguments isn't asked about separately. A question about several secrets names only the first. A hook registered while a call waits to run can change its arguments without a new check.
- Known limit of the shell checks: a rule such as `read(**/.env*)=deny` also refuses some harmless patterns, such as `cat chat-*.ts`; name the files instead.

### Added

- `provider-soup enable` starts provider-soup now and whenever you log in, and `provider-soup disable` undoes both. `borril` uses the one that is running. Update provider-soup to get this.
- `provider-soup completions SHELL` prints a completion script, and provider-soup's installer sets up Tab completion for bash and fish.

### Changed

- `cd src; cat ../README.md` asks, because the `cd` may fail. `cd src && cat ../README.md` still runs. `git config --file` and `--blob` ask too, because they can print a file your read rules protect.
- A shell command over 64 KiB, or with more than 64 directory changes or very deep nesting, asks except in `allow_all` or where your rules allow the whole tool, and a rule such as `bash(cat *)` doesn't allow it. If part of a command couldn't be checked and you have a deny or ask rule for shell commands or file reads, it asks in every mode. The coding plugin refuses such a command when it has secret paths and nobody approved it.
- `borril` refuses a Python file that leaves its agent running, and says so. Start the agent under `if __name__ == "__main__":`.
- Rust: `BorrilStore` has a new method, `suspended_turn_id`, with a default body. A store of your own compiles unchanged; implement the method there to get the first fix below.
- provider-soup keeps your providers' keys in the operating system's keychain, and in a file only you can read when there is no keychain. The new version moves the keys you already saved when it starts. Update provider-soup to get this.

### Fixed

- Answering an approval, or cancelling the turn that waits for it, finds the right turn after a failed proactive check or after old events were pruned. The answer's stream could name another turn and never end, and the cancellation did nothing.
- Python: `close()` ends a reconnect that is under way. The client could connect again after `close()` had returned and take the host slot. `connect()` during a reconnect replaces it.
- Python: `close()`, or a `connect()` that replaces a reconnect, no longer raises `CancelledError` when it meets a reconnect that has just begun or follows a `close()` that was cancelled.
- An error that keeps an agent from starting in the native terminal is raised by `agent.repl()` instead of being dropped.
- A recall query that contains a NUL character works on SQLite, as it does on Postgres.
- OpenCode Go works through provider-soup again. It refuses requests without a session ID (`MissingSessionID`), and provider-soup now sends one for each conversation. Update provider-soup to get this. `borril` tells it which conversation a request belongs to, so the ID stays the same after a compaction.

## [0.4.0] - 2026-12-24

### Added

- macOS builds, for Apple silicon and Intel, on macOS 12 and later. The installer, the PyPI and npm packages and `borril upgrade` pick the right one. macOS support is experimental.
- provider-soup, a separate local program that serves OpenAI Chat, OpenAI Responses, Anthropic and Gemini requests and passes them to any provider it has a folder for, converting between the formats. `borril connect`, `/connect` and the first run offer it, and its models appear as `soup/PROVIDER/MODEL` with the prices it reports. It listens on a Unix socket only its user can open; its web dashboard is optional.
- The npm packages are published by the release workflow, with the other release files.
- `borrild --listen IP:PORT` serves the protocol over TCP with TLS, and a connection must present the daemon's auth token in its first `host.hello`. Plaintext TCP is allowed only on loopback, with `--listen-plaintext`. The SDKs connect with `BorrilClient.connect_tcp` / `connectTcp` or `Agent(address=...)`, and the compose example connects the app container this way.
- Host pools: with `pool="web"` on `Agent` or `BorrilClient` (`pool: "web"` in TypeScript), every worker process of a web app (`gunicorn -w 4`, `node:cluster`, several pods) hosts the agent on one daemon. Each tool call, gate, hook and reply callback goes to the live member with the fewest calls in flight, a call held by a member that exits fails as with one host, and a member whose tools, agents or hooks differ is refused with an error naming the difference, unless it joins with `takeover` for a rolling deploy. Without a pool, a second host still fails with `-32005`. `daemon.stats` lists each pool's members.

### Changed

- Nightly builds are tagged `v<next patch>-nightly.<commit>`, such as `v0.3.1-nightly.1d40d00`, instead of `v0.3.1d40d00`, which read like release `0.3.1`. `--release` and `--channel nightly` accept both formats. The installer of `0.3.0` only knows the old format: once the old nightlies are pruned, upgrade past `0.3.0` to keep using `--channel nightly`.
- A model price without a cache price counts cached tokens at the input price, in costs, spend limits and the production profile, including prices sent to `borrild`.
- Calls to loopback addresses no longer go through an HTTP proxy.
- Rust: `ToolRegistrationMeta` has a new public field, `recovery`. Code that lists every field needs `recovery: Recovery::default()` or `..Default::default()`.
- A `borrild` 0.3.0 ignores the `recovery` setting of a tool registered by a 0.4.0 SDK, without an error. Upgrade a shared daemon before you use it.

### Fixed

- A turn interrupted by a restart resumes when every tool call it recorded has a stored result, instead of ending with `RecoveryRequired`. For a call without one, a tool can declare `recovery`: `rerun` runs it again and `report` tells the model it may have run.
- In the CLI, a message the running turn can't take is queued for after it, instead of asking you to send it again.
- `uninstall.sh --purge` deletes the provider keys in the system keychain, and names any key it could not delete.
- Restoring files after an undo no longer deletes a file over the checkpoint size limit when the file appeared while a snapshot was being taken.
- In both SDKs, a turn that ends just as its stream reaches the idle timeout delivers its last events instead of raising a timeout.

## [0.3.0] - 2026-12-23

First release under the `0.x` numbering, for Linux. It supersedes the development builds tagged `1.0` to `1.1.2`. macOS builds follow in 0.4.0.

[Unreleased]: https://github.com/Tsurgcom/borril/compare/v0.4.1...HEAD
[0.4.1]: https://github.com/Tsurgcom/borril/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/Tsurgcom/borril/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/Tsurgcom/borril/releases/tag/v0.3.0
