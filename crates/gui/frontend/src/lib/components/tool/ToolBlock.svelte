<script lang="ts">
  import { ArrowRight, ChevronDown, ChevronRight } from "lucide-svelte";
  import type { ToolCall } from "../../state.svelte";
  import {
    compactArgs,
    extractTarget,
    extraMeta,
    formatElapsed,
    handleJumpToSession,
    parsePostMessageArgs,
    postMessageSessionTarget,
    toolLabel,
  } from "./tool-utils";
  import { agentLabel } from "../chat/agent-label";
  import ToolIcon from "./ToolIcon.svelte";
  import ToolBody from "./ToolBody.svelte";

  let {
    tool,
    isFirst = false,
    isLast = false,
  }: {
    tool: ToolCall;
    isFirst?: boolean;
    isLast?: boolean;
  } = $props();

  let expanded = $state(false);
  const target = $derived(extractTarget(tool.tool_name, tool.arguments ?? ""));
  const meta = $derived(extraMeta(tool.tool_name, tool.arguments ?? ""));
  const postMessageTarget = $derived(
    postMessageSessionTarget(tool.tool_name, tool.arguments ?? "") ?? undefined,
  );
  const postMessageArgs = $derived(
    postMessageTarget ? parsePostMessageArgs(tool.arguments ?? "") : null,
  );
  /** 收信 agent 的展示名：优先 alias，退回短 id。 */
  const postMessageAlias = $derived(
    postMessageTarget ? agentLabel(postMessageTarget) : "",
  );
  const sessionTarget = $derived(tool.subagent_session_id ?? postMessageTarget);
  const isSubagent = $derived(Boolean(tool.subagent_session_id));
  const label = $derived(toolLabel(tool.tool_name, isSubagent));

  function statusDotClass(status: string): string {
    switch (status) {
      case "running":
        return "bg-primary";
      case "completed":
        return "bg-success";
      case "failed":
        return "bg-error";
      default:
        return "bg-muted-foreground";
    }
  }
</script>

<div class="relative flex gap-1">
  <div class="relative w-3 shrink-0 pt-0.5" aria-hidden="true">
    {#if !(isFirst && isLast)}
      <span
        class="absolute left-1/2 w-px -translate-x-1/2 bg-border/70 {isFirst
          ? 'bottom-0 top-[16px]'
          : isLast
            ? 'bottom-[calc(100%-16px)] top-0'
            : 'inset-y-0'}"
      ></span>
    {/if}
    <span class="relative z-10 flex h-7 items-center justify-center">
      <span
        class="flex size-3 items-center justify-center rounded-full border border-border bg-background"
      >
        {#if tool.status === "running"}
          <span class="relative flex size-1.5 items-center justify-center">
            <span
              class="absolute size-2 rounded-full bg-primary/70 motion-safe:animate-ping"
            ></span>
            <span
              class="absolute size-2.5 rounded-full bg-primary/25 blur-[2px]"
            ></span>
            <span class="relative size-1.5 rounded-full bg-primary"></span>
          </span>
        {:else}
          <span class="size-1.5 rounded-full {statusDotClass(tool.status)}"
          ></span>
        {/if}
      </span>
    </span>
  </div>

  <div class="min-w-0 flex-1 py-0.5">
    <div
      class="flex min-h-7 items-center gap-2 rounded-md px-0.5 transition-colors hover:bg-secondary/40"
    >
      <button
        type="button"
        onclick={() => (expanded = !expanded)}
        class="flex min-w-0 flex-1 items-center gap-2 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        aria-expanded={expanded}
      >
        <ToolIcon
          toolName={tool.tool_name}
          isRunning={tool.status === "running"}
          className="size-3.5 shrink-0 text-muted-foreground"
        />
        <span class="shrink-0 text-xs font-medium text-foreground">{label}</span
        >
        {#if postMessageTarget}
          <span class="flex-1"></span>
        {:else if target}
          <span
            class="min-w-0 flex-1 truncate text-[11px] text-muted-foreground {isSubagent
              ? ''
              : 'font-mono'}"
          >
            {target}
          </span>
        {:else if tool.arguments}
          <span
            class="min-w-0 flex-1 truncate font-mono text-[11px] text-muted-foreground"
          >
            {compactArgs(tool.arguments, 80)}
          </span>
        {:else}
          <span class="flex-1"></span>
        {/if}
        {#if meta && !postMessageTarget}
          <span
            class="hidden shrink-0 text-[10px] text-muted-foreground sm:inline"
          >
            {meta}
          </span>
        {/if}
        {#if tool.elapsed_ms && tool.elapsed_ms > 0}
          <span class="shrink-0 text-[11px] tabular-nums text-muted-foreground">
            {formatElapsed(tool.elapsed_ms)}
          </span>
        {/if}
        {#if expanded}
          <ChevronDown class="size-3.5 shrink-0 text-muted-foreground" />
        {:else}
          <ChevronRight class="size-3.5 shrink-0 text-muted-foreground" />
        {/if}
      </button>

      {#if postMessageTarget}
        <button
          type="button"
          onclick={() => handleJumpToSession(postMessageTarget)}
          class="inline-flex h-6 shrink-0 items-center gap-1 rounded-full bg-info/10 px-1.5 text-[11px] font-medium text-info transition-colors hover:bg-info/20 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          title={`Open ${postMessageAlias}`}
          aria-label={`Open ${postMessageAlias}`}
        >
          {postMessageAlias}
        </button>
        {#if postMessageArgs?.title}
          <span
            class="hidden min-w-0 max-w-40 shrink truncate text-[11px] text-muted-foreground sm:inline"
            title={postMessageArgs.content}
          >
            {postMessageArgs.title}
          </span>
        {/if}
      {/if}

      {#if sessionTarget && !postMessageTarget}
        <button
          type="button"
          onclick={() => handleJumpToSession(sessionTarget!)}
          class="group/open inline-flex h-6 shrink-0 items-center gap-1 rounded px-1.5 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-primary/10 hover:text-primary focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          title="Open target session"
          aria-label="Open target session"
        >
          <span class="hidden sm:inline">Open</span>
          <ArrowRight
            class="size-3 transition-transform group-hover/open:translate-x-0.5"
          />
        </button>
      {/if}
    </div>

    {#if expanded}
      <div class="mt-1 overflow-hidden px-0.5">
        <ToolBody {tool} embedded />
      </div>
    {/if}
  </div>
</div>
