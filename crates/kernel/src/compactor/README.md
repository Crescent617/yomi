# Compactor

The compactor keeps long conversations within the model context window while preserving prompt-cache reuse.

## Trigger

Compaction runs when estimated request input reaches the earliest of:

```text
context_window × threshold_ratio
context_window - safety_buffer - summary_prompt - minimum_summary_output - thinking_budget (Anthropic thinking only)
```

The default ratio is `0.9`. The reserve threshold is applied only when the context window can fit it; smaller windows keep the ratio trigger and rely on request budgeting to return an explicit insufficient-context error. The window here is the session's **effective** context window: a per-session override (settings 袋，见 docs/design/session-context-window.md) replaces the model's configured value at model-resolution time. Token accounting uses the same estimator as request output budgeting:

- Reuse the latest assistant message's real total usage and estimate only later messages.
- Otherwise estimate all model-facing messages and tool definitions. Internal metadata is excluded.

## Full compaction

Full compaction is the default path:

1. Send the original system message, sanitized conversation history, and the same ordered tool definitions as a normal agent request.
2. Append `summary_prompt.txt` as the final user message. This preserves the normal request prefix for prompt-cache sharing. The prompt asks for a single `<summary>` block grounded in user messages and tool outputs, prioritizing the latest user intent and requiring a concrete next step with anchors when work remains.
3. Accept only a non-empty response that finishes normally and makes no tool calls. Retain a complete `<summary>` block, discard any legacy `<analysis>` wrapper if emitted, reject malformed compactor XML, and accept plain text only when no compactor tags are present.
4. Replace old history with a continuation summary plus any configured recent-message suffix (`keep_recent_messages` defaults to `0`). Internal metadata is excluded and retained tool results always include their assistant tool-call batch.
5. Preserve the Agent's original system message separately, clear stale token-usage baselines, and persist every actual history rewrite.

The continuation message places deterministic handoff lists extracted by the kernel from the untrimmed sanitized history (no extra model call) after the summary and before the final resume directive: up to 10 recently loaded skills (`read` of `*SKILL.md` recorded as `<dir> (<path>)`, plus legacy `skill` targets) and up to 10 recently modified files (`edit` / `write`), including only calls with a matching successful tool result in the same batch (dangling calls and failed calls are excluded). Paths are flattened to one line and backtick-quoted. Bodies are never auto-reloaded; the agent re-reads a skill's `SKILL.md` (via the path in the handoff or `# Skills` index) or re-reads a file before relying on it. Because earlier tool calls are replaced by the summary, the summary prompt instructs the model to carry still-relevant entries from prior handoff lists into sections 0b and 4 on subsequent compactions.

The first summary attempt uses the complete history to preserve prompt-cache reuse. If the provider explicitly reports a context-window overflow (or local input budgeting rejects the summary request), full compaction retries up to three times. Retries first drop the oldest whole user-led rounds (at least 20% of remaining rounds, always keeping at least one round) until the remaining history fits the compactor's `threshold` budget. When the remaining single round alone still exceeds that budget — typical for one user message followed by dozens of tool steps, which forms only one `Role::User` round — trimming continues inside that round by dropping complete tool batches (each assistant tool-call message stays with its tool results) from the oldest side while keeping its leading user message and system prefix, so the summary input still starts with a user message and has intact tool chains. Each overflow retry also lowers the target budget to 80% of the previous retry's target so provider-reported overflows that local estimates already thought fit still shed substantially more history. Retries append an explicit truncation note to the summary prompt so the model does not invent the missing beginning or treat stale goals as active. This emergency trimming only affects the summary request; stored history is replaced only after a valid summary succeeds.

The summary request passes the session's `ModelConfig` unchanged through `resolve_request_config`, preserving the configured output limit and thinking settings (only clamped to the remaining context window minus the safety buffer). When Anthropic extended thinking is enabled, `summary_reserve` also reserves `thinking.budget_tokens` so the first untrimmed attempt has room for both thinking and the summary. If remaining context clamps the output budget and causes `MaxTokens` or an undersized thinking budget, compaction treats it as context overflow and retries after trimming the oldest rounds.

## Micro-compaction

Micro-compaction replaces old tool results with a marker while retaining recent tool results. It is disabled by default because rewriting history invalidates the cacheable message prefix.

It can be enabled with `agent.compactor.micro_compact_enabled = true` in the TOML configuration. When enabled, auto-compaction tries micro-compaction first and falls back to full compaction if the result is still above the threshold.
