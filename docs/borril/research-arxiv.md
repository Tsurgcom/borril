# Borril — arXiv Evidence Base & Design Rules (recency-audited 2026-12-12)

I checked every paper cited here on its arxiv.org abstract page for title, authors, ID, year and claims. Where the abstract doesn't name the models, I took the model lists from the arXiv HTML full text.

**Correction:** the first version said it covered 37 papers. It covered **36**.

## Classification labels

- **FUND** (KEEP-FUNDAMENTAL): the contribution is a concept or a method, so it holds regardless of model generation.
- **CUR** (KEEP-CURRENT): the empirical result was measured on models from about mid-2025 or later.
- **STALE**: the empirical claim was measured only on older models.

## Recency table

| # | Paper (arXiv) | Class | Models / basis | Action |
|---|---|---|---|---|
| 1 | SWE-agent ACI (2405.15793) | FUND | GPT-4 Turbo / Claude 3 Opus. The numbers are stale; the ACI principle stands. | Keep the principle. |
| 2 | Tool Documentation zero-shot (2308.00675) | STALE | ChatGPT (GPT-3.5) era | Replaced by #3. |
| 3 | MCP Tool Descriptions Are Smelly (2602.14878) | CUR | GPT-4.1, Qwen3-Coder-480B, GLM-4.5, Qwen3-Next-80B | Keep. |
| 4 | RAG-MCP (2505.03275) | STALE | qwen-max-0125 | Weakened by MCPVerse (2508.16260). |
| 5 | Less is More, edge function calling (2411.15399) | STALE | Small edge models | Weakened for frontier models by MCPVerse; still relevant for small local models. |
| 6 | CodeAct (2402.01030) | STALE (concept FUND) | GPT-4 / Llama 2 era | Replaced by The Bitter Lesson of Tool Calling (2608.06370). |
| 7 | Lost in the Middle (2307.03172) | STALE | GPT-3.5, Claude 1.3, etc. | Length degradation is re-confirmed by 2605.12366, 2602.16069 and 2601.02872. The *middle-position* effect is not re-tested on frontier models, so treat it as a hypothesis. |
| 8 | NoLiMa (2502.05167) | STALE (borderline) | 13 models up to early 2025, incl. GPT-4o | Same successors as #7. |
| 9 | Context Length Alone Hurts (2510.05381) | STALE (borderline) | GPT-4o, Claude 3.7 Sonnet, Gemini 2.0, Llama 3.1 8B, Mistral 7B | Replaced by 2602.16069. |
| 10 | Complexity Trap, masking vs summarization (2508.21433) | CUR | Qwen3-32B (with and without thinking), Qwen3-Coder-480B, Gemini 2.5 Flash (with and without thinking) | Keep; strengthened by 2609.26779 and 2610.31710. |
| 11 | MemGPT (2310.08560) | FUND | Architecture (GPT-4 era) | Keep as a pattern. |
| 12 | A-MEM (2502.12110) | STALE | GPT-4o / 4o-mini-era models | No modern replication found; treat as a hypothesis. |
| 13 | Mem0 (2504.19413) | STALE | GPT-4o-mini era | Accuracy claim weakened by 2603.04814. |
| 14 | ACE (2510.04618) | CUR | DeepSeek-V3.1 | Keep. |
| 15 | Recursive Language Models (2512.24601) | CUR | GPT-5, Qwen3 | Keep. |
| 16 | MEM1 (2506.15841) | STALE | Qwen2.5-7B (RL-trained) | No modern replication found; treat as a hypothesis. |
| 17 | ReAct (2210.03629) | FUND | Loop shape | Keep. |
| 18 | Reflexion (2303.11366) | FUND (numbers stale) | GPT-4 era. The concept is reflecting on external feedback. | Keep the concept. |
| 19 | LLMs Cannot Self-Correct Reasoning Yet (2310.01798) | STALE | GPT-3.5/4 era | Replaced by 2607.24300. The claim holds in a refined form (see substitutions). |
| 20 | Lost in Multi-Turn Conversation (2505.06120) | CUR (borderline) | 15 models incl. o3, GPT-4.1, Gemini 2.5 Pro/Flash, Claude 3.7, DeepSeek-R1, Llama 4 | Keep. The reasoning models degraded too. |
| 21 | Why Do Multi-Agent Systems Fail? (MAST, 2503.13657) | FUND | Taxonomy (GPT-4o / Claude 3 era traces) | Keep the taxonomy; numbers come from #22. |
| 22 | Towards a Science of Scaling Agent Systems (2512.08296) | CUR | GPT-5 / 5-mini / 5-nano, Gemini 2.0 Flash, 2.5 Flash, 2.5 Pro, Claude Sonnet 3.7 / 4 / 4.5 | Keep. |
| 23 | Agentless (2407.01489) | STALE | GPT-4o | Weakened. Modern minimal *agent loops* work well (2602.16069 used the minimal mini-SWE-agent harness). No verified head-to-head with a fixed pipeline. |
| 24 | τ-bench (2406.12045) | FUND | The pass^k metric and state-based grading; scores stale | Keep the method. |
| 25 | AI Agents That Matter (2407.01502) | FUND | Methodology | Keep. |
| 26 | Holistic Agent Leaderboard, HAL (2510.11977) | CUR | GPT-5, o3, o4-mini, GPT-4.1, Claude Opus 4.1, Claude 3.7, DeepSeek V3 / R1, Gemini 2.0 Flash | Keep. |
| 27 | Agentic Benchmark Checklist, ABC (2507.02825) | FUND | Methodology | Keep. |
| 28 | InjecAgent (2403.02691) | STALE | GPT-4 / GPT-3.5 era | Replaced by 2603.15714 and 2605.17986. Attack rates are lower but not zero. |
| 29 | AgentDojo (2406.13352) | FUND (results stale) | The benchmark | Keep as test infrastructure. |
| 30 | CaMeL (2503.18813) | FUND + CUR | o3, o4-mini, GPT-4.1, Claude Sonnet 4, Gemini 2.5 Pro / Flash | Keep. |
| 31 | Design Patterns vs Prompt Injection (2506.08837) | FUND | Architecture | Keep. |
| 32 | Spotlighting (2403.14720) | STALE | GPT-3.5/4 era, static attacks | Weakened by 2510.09023; delimiters are defense-in-depth only. |
| 33 | The Attacker Moves Second (2510.09023) | FUND (+2025) | Adaptive-attack methodology | Keep. |
| 34 | Prompt Cache (2311.04934) | FUND | Systems mechanism | Keep. |
| 35 | Don't Break the Cache (2601.06007) | CUR | GPT-5.2, Claude Sonnet 4.5, Gemini 2.5 Pro (+GPT-4o) | Keep. |
| 36 | Silent and Costly, caching mis-integration (2610.34817) | CUR | 2026 study of agent codebases | Keep. |

---

## Substitutions and successors (all verified on their arxiv.org abstract pages)

**Long-context degradation.** These replace 2307.03172, 2502.05167 and 2510.05381.
- **Classifier Context Rot: Monitor Performance Degrades with Context Length.** Martin, Roger, 2026. [2605.12366](https://arxiv.org/abs/2605.12366)
  - Models: Opus 4.6, GPT-5.4, Gemini 3.1.
  - Finding: the models missed a dangerous agent action 2–30x more often when it came after 800K benign tokens. Periodic reminders partially mitigate this.
- **The Limits of Long-Context Reasoning in Automated Bug Fixing.** Raju, Ji, Upasani, Li, Thakker, 2026. [2602.16069](https://arxiv.org/abs/2602.16069)
  - Models: GPT-5-nano, DeepSeek-R1-0528, Qwen3-Coder-30B.
  - Finding: successful agent runs mostly stayed under 20–30k tokens, and longer contexts correlated with failure. With perfect retrieval at 64k, single-shot patching collapsed (0–7%). The authors report a large gap between nominal and usable context.
- **LongBench Pro.** Chen et al., 2026. [2601.02872](https://arxiv.org/abs/2601.02872)
  - Models: 46 LLMs.
  - Finding: effective context length is typically shorter than the claimed length.
- Verdict: the general claim is **confirmed** on current models. The specific "middle position" U-curve was **not re-tested**.

**Compaction.** These strengthen 2508.21433.
- **CliffCompaction: Cost-Efficient Compaction for Long-Horizon Coding Agents.** Nguyen, Cho, Chen, Dettmers, 2026. [2609.26779](https://arxiv.org/abs/2609.26779)
  - Models: compared against Kimi K2.6, Opus 4.6 / 4.7 and GPT-5.3 Codex.
  - Finding: compaction that only truncates or drops content, never rephrasing, and that always works from the original content, cut cost by up to 50%. It kept or improved Terminal-Bench scores and sustained sessions of 1M+ tokens.
- **Compact-Bench: Measuring What Context Compaction Costs Long-Horizon Coding Agents.** Sun et al., 2026. [2610.31710](https://arxiv.org/abs/2610.31710)
  - Models: 14 summarizer backbones, including Claude Opus 4.8 and Kimi-K3.
  - Finding: LLM summaries retained at most 16% of recurring details, versus 79.1% for mechanical extraction. Summarization damaged 5–64% of resumable successes, depending on the backbone. Production summaries retained 15.7%.
- Verdict: **confirmed and strengthened**. Mechanical, non-rewriting compaction should be the default.

**Tool count and tool selection.** These weaken 2411.15399 and 2505.03275.
- **MCPVerse.** Lei, Yang, Sun, Lin, 2025. [2508.16260](https://arxiv.org/abs/2508.16260)
  - Benchmark: 550+ real tools, a 140k-token action space.
  - Finding: most models degrade as the tool set grows, but agentic models such as Claude-4-Sonnet *improved* with the larger set.
- Verdict: **weakened and model-dependent**. Aggressive filtering helps weaker and small models but may hurt agentic frontier models.

**Action format.** This replaces 2402.01030.
- **The Bitter Lesson of Tool Calling.** Patel, Sen, Lumer, Subbiah, 2026. [2608.06370](https://arxiv.org/abs/2608.06370)
  - Benchmark and models: BFCL v4, 14 models, including the GPT-5.6 family.
  - Finding: programmatic (code) tool calling matched or beat JSON tool calling in 11 of 14 models, and in 13 of 14 on parallel fan-out. The GPT-5.6 family improved by 10.6%. JSON degraded under context rot while code calling stayed stable.
- Verdict: **confirmed** on current models.

**Self-correction and verification.** This replaces 2310.01798.
- **Self-Authored Verification Is Unreliable in Heuristic Self-Improving Agents.** Guo et al., 2026. [2607.24300](https://arxiv.org/abs/2607.24300)
  - Models: GPT-5.5, Gemini-3-Flash, DeepSeek-V4-Flash, Kimi-K2.5, MiniMax-M2.7, Doubao-Seed-2.0-Pro and Qwen3.6-Plus.
  - Finding: tests the agent writes for itself stay near-perfect while real deployment performance degrades. Adding a sealed check run by the harness, which only accepts or rejects, beat the baselines.
- Verdict: the claim holds in refined form. Modern reasoning models do verify within their own chain of thought. What remains is that **verification run by the agent itself is not a trustworthy acceptance signal**. The acceptance check has to sit outside the agent's control.

**Long-term memory.** This weakens 2504.19413.
- **Beyond the Context Window: Fact-Based Memory vs. Long-Context LLMs for Persistent Agents.** Pollertlam, Kornsuwannawit, 2026. [2603.04814](https://arxiv.org/abs/2603.04814)
  - Setup: GPT-5-mini with long context, against a Mem0-based memory system.
  - Finding: long-context GPT-5-mini had *higher* factual recall on LongMemEval and LoCoMo. The memory system was competitive on persona consistency. It became cheaper than long context after about 10 turns at 100k tokens.
- Verdict: **the accuracy advantage is overturned** on current models. Memory is now a cost and persistence tool, not an accuracy tool.

**Prompt injection.** These replace 2403.02691 and 2403.14720.
- **How Vulnerable Are AI Agents to Indirect Prompt Injections? Insights from a Large-Scale Public Competition.** Dziemian et al., 2026. [2603.15714](https://arxiv.org/abs/2603.15714)
  - Scale: 13 frontier models, 272k attacks.
  - Finding: every model was vulnerable, with attack success ranging from 0.5% (Claude Opus 4.5) to 8.5% (Gemini 2.5 Pro). Capability correlated only weakly with robustness, and universal attacks transferred across model families.
- **LivePI.** Zhao, Bhaskar, Dobriban, 2026. [2605.17986](https://arxiv.org/abs/2605.17986)
  - Models: GPT-5.3-Codex, Claude Opus 4.6, Gemini 3.1 Pro, Kimi K2.5, GLM-5.
  - Finding: total attack success was 10.7–29.6% in realistic deployments. A defense of prompt filtering plus **pre-execution tool-call authorization** intercepted every malicious completion in the GPT-5.3-Codex setting.
- Verdict: attack rates are **lower but not eliminated**, so architectural enforcement is still required.

**Not replicated (treat as hypotheses):**
- the middle-position effect (2307.03172)
- Zettelkasten-style memory linking (2502.12110)
- an RL-trained constant-size rolling state (2506.15841)
- fixed pipelines beating agent loops (2407.01489)

---

## Revised design rules

Each rule lists its evidence and the evidence class.

1. **Minimal loop, hooks for the rest.**
   - Rule: a ReAct-style loop with hooks around the model call, around each tool call, and on stop. Keep the steps short, because success comes from decomposing work into short steps, not from long context.
   - Evidence: 2210.03629 (FUND), 2407.01502 (FUND), 2602.16069 (CUR). Agentless is downgraded to support only.
2. **Design tools as the agent-computer interface.**
   - Rule: few, high-level tools with bounded, structured output and actionable errors. Offer an optional sandboxed code-execution tool for fan-out and chaining.
   - Evidence: 2405.15793 (FUND), 2608.06370 (CUR).
3. **Descriptions are the contract.**
   - Rule: lint each tool description for a stated purpose, parameter meanings and return shape, and keep it compact.
   - Evidence: 2602.14878 (CUR).
4. **Tool exposure is model-dependent.** ⚠ Partly rests on stale evidence.
   - Rule: don't hard-cap the tool count. Provide an optional selector (static subsets or retrieval) and turn it on for small or local models. For agentic frontier models, the default is to expose the full stable set. In either case, keep the set fixed for the whole session.
   - Evidence: MCPVerse 2508.16260 (CUR), 2601.06007 (CUR). The case for filtering on small models rests on 2411.15399 and 2505.03275 (STALE).
5. **Budget against usable context, not the advertised window.**
   - Rule: set a soft limit well below the window. Re-inject the critical state (task, plan, constraints) periodically near the end of the context.
   - Evidence: 2605.12366 (CUR, where reminders help), 2602.16069 (CUR), 2601.02872 (CUR). Putting state at the head *because of the middle-position effect* is a hypothesis only.
6. **Compact mechanically first.**
   - Rule:
     - Tier 1: mask or drop old observations and truncate, never rephrase, always working from the original content.
     - Tier 2: LLM summary only as a last resort.
     - Tier 3: a fresh context with a state handoff.
   - Compact in batches at a threshold.
   - Evidence: 2508.21433 (CUR), 2609.26779 (CUR), 2610.31710 (CUR), 2505.06120 (CUR, borderline). A rolling learned state (MEM1) is a hypothesis only.
7. **Keep large data out of the context.**
   - Rule: store big outputs as handles the model reads in slices, or hands to subagents or the code tool.
   - Evidence: 2512.24601 (CUR), 2608.06370 (CUR), 2310.08560 (FUND).
8. **Memory is for persistence and cost, not accuracy.** *(Revised.)*
   - Rule: within a session, keep compacted raw history. Use a pluggable `MemoryStore` for persistence across sessions, or when long context gets too expensive (break-even is about 10 turns at 100k). Update learned playbooks incrementally.
   - Evidence: 2603.04814 (CUR), 2510.04618 (CUR), 2310.08560 (FUND). A-MEM-style linking is a hypothesis only.
9. **The acceptance signal must sit outside the agent.**
   - Rule: run a stop-time verifier whose check the agent cannot see or edit (tests, schema or state). Self-written tests and self-critique are hints, not acceptance.
   - Evidence: 2607.24300 (CUR), 2303.11366 (FUND).
10. **Single agent by default.**
   - Rule: use single-agent execution as the baseline. Compare isolated workers on decomposable tasks at equal total budget and verify their results independently. Treat the crossover point as specific to the workload and model.
    - Evidence: 2512.08296 (CUR), 2503.13657 (FUND).
11. **Security by architecture.**
    - Rule: tag every message with where it came from and whether it is trusted. Authorize each tool call before execution, outside the model. Offer quarantined LLMs and plan-then-execute modes. Delimiters around untrusted content are defense-in-depth only. Test against adaptive attacks.
    - Evidence: 2503.18813 (FUND + CUR), 2506.08837 (FUND), 2605.17986 (CUR), 2603.15714 (CUR), 2510.09023 (FUND).
12. **Cache-friendly prefix.**
    - Rule: an append-only, byte-stable prefix (tools, then system prompt, then history), with volatile content at the end. Track the cache-hit rate as telemetry and assert on it in tests.
    - Evidence: 2601.06007 (CUR), 2610.34817 (CUR), 2311.04934 (FUND).
13. **Evaluate reliability and cost.**
    - Rule: report pass^k and grade on end state. Show cost, latency and accuracy together, use holdouts and a no-op baseline that must score 0, and inspect the traces.
    - Evidence: 2406.12045 (FUND), 2407.01502 (FUND), 2507.02825 (FUND), 2510.11977 (CUR).

**Rules resting only on stale evidence:** none after revision. The stale-only *sub-claims*, which are now hypotheses:
- tool filtering for small models (rule 4)
- placement driven by the middle-position effect (rule 5)
- a learned rolling state (rule 6)
- linked-note memory (rule 8)

The [production research review](production-research.md) adds recent checkpoint and resume studies. Borril's own recovery and external-effect guarantees still require conformance and fault-injection evidence.
