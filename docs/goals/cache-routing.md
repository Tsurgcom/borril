# Bounded cost of a pause

Target: release 0.4.

## Goal

When a turn ends or starts to wait, Borril decides what to do with the prompt cache from what it knows about the wait, and the money it can lose on a wrong guess has a limit.

- **Known waits are computed, unknown waits are bounded.** For a known wait, compare the prices and take the cheapest route. For an unknown wait, Borril keeps the cache warm until it has spent `keep_warm_percent` of what rewriting the prefix would cost, then summarizes a large context or lets it expire.
- **Waits inside a turn count.** A schedule or proactive check has a due time, and a running tool has a deadline. An approval, a question or a subagent has no fixed time, but the turn is almost certain to go on. Today's [idle compaction](../design/models-and-context.md) covers none of the waits inside a turn. A due time is only the latest end of a pause, because the person may write first.
- **The lifetime is chosen only when the prefix is written anyway:** on the first call, after a cold return or after a compaction. The one-hour lifetime is used when enough of the person's recent pauses outlasted five minutes. Without a history it is five minutes.
- **A one-hour entry is refreshed hourly.** Holding 100,000 tokens this way costs about $0.02 an hour on Claude Opus 5.6, against about $0.30 for a five-minute entry.
- **A summary must win by a margin,** because it loses detail and a warm cache doesn't.
- **One setting.** `keep_warm_percent`, with 0 to turn it off.

## Why

A longer lifetime costs more to write, so it pays only when the pause falls between the two lifetimes. No fixed choice suits both a quick chat and an agent used three times a day.

A general estimator of cost against speed was considered. The two rarely conflict, because a warm cache is both cheaper to read and faster to answer from. In a simulation over invented pauses, the rule above cost as much as an estimator that learned each person's habits, and did better when the history was misleading.

Choosing a model or an effort for each step by the same means is not part of this. A switch can drop the cache, and quality can't be predicted from a price.

This replaces the rule that no request is ever sent only to keep a cache warm.

## Limits

- Requests that keep a cache warm count against the spend caps and stop when a cap refuses them.
- They stop at the first one that is billed as a write, and are never sent for a model without a known price.
- Their times are spread out, and a daemon sends only so many a minute.
- An agent with typed output gets none, because Anthropic refuses such a request.

## Needs measuring

- How long real pauses are, from the traces Borril already stores. The simulated ones are invented, and so are 25 percent as the default and four of the last twenty pauses as the test for the longer lifetime.
- That a request without output, built from Borril's own request, finds the cache and refreshes it for both lifetimes.
- The time to a first token with a cold and a warm cache at 30,000, 100,000 and 300,000 tokens.
- What a summary written while idle loses.

## Done when

- One-hour writes are priced and reserved at their own rate. `cache_write_1h` is stored in the catalog today and never used.
- `CacheRetention::Extended`, which the adapters can send and the runtime never asks for, is used by this rule or deleted, and matches what OpenAI documents now.
- A replay of recorded pauses costs less than today's rule. An estimator that learns is added only if it beats this rule by 5 percent on them.
- Tests cover a person who never returns: the money spent keeping warm stays within the limit.
