<script lang="ts">
  /**
   * SubagentRow：Agents 列表的统一行组件，右栏密排与气泡 popover 宽松
   * 两种密度。点击行开 QuickLook 只读弹窗；行尾的展开箭头进完整会话。
   */
  import { ArrowRight, Bot, CheckCircle2 } from "lucide-svelte";
  import type { SubagentInfo } from "../../api";
  import { activateSession } from "../../session";
  import { clock } from "../../clock.svelte";
  import { formatDuration } from "../../utils";
  import { elapsedLabel } from "../layout/status-activity";
  import StatusDot from "../layout/StatusDot.svelte";
  import { openSubagentPeek } from "./subagent-peek.svelte";
  import {
    formatSubagentPhase,
    isActiveSubagent,
    msgCountLabel,
    subagentDescription,
    subagentDurationMs,
  } from "./running-subagents";

  let { subagent, dense = false }: { subagent: SubagentInfo; dense?: boolean } =
    $props();

  const active = $derived(isActiveSubagent(subagent));
  const durationMs = $derived(subagentDurationMs(subagent));
</script>

<div
  class="group flex w-full items-center rounded-md text-left transition-colors hover:bg-secondary/60 {dense
    ? 'gap-1.5 px-1.5 py-1 text-[11px]'
    : 'gap-2 px-3 py-2'}"
>
  <button
    type="button"
    class="flex min-w-0 flex-1 items-center text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring {dense
      ? 'gap-1.5'
      : 'gap-2'}"
    onclick={() => openSubagentPeek(subagent)}
    title={subagentDescription(subagent)}
    aria-label={`Quick look: ${subagentDescription(subagent)}`}
  >
    {#if dense}
      <Bot class="size-3 shrink-0 text-info" />
      <span class="min-w-0 flex-1 truncate"
        >{subagentDescription(subagent)}</span
      >
      {#if active}
        <StatusDot phase={subagent.phase} />
        <span class="shrink-0 tabular-nums text-muted-foreground">
          {elapsedLabel(subagent.created_at, clock.now)}
        </span>
      {:else}
        <CheckCircle2 class="size-3 shrink-0 text-success" />
        {#if durationMs != null}
          <span class="shrink-0 tabular-nums text-muted-foreground">
            {formatDuration(durationMs)}
          </span>
        {/if}
      {/if}
    {:else}
      <span
        class="flex size-6 shrink-0 items-center justify-center rounded-md bg-info/10 text-info"
      >
        <Bot class="size-3.5" />
      </span>
      <span class="min-w-0 flex-1">
        <span class="block truncate text-sm font-medium text-foreground">
          {subagentDescription(subagent)}
        </span>
        <span
          class="flex items-center gap-1.5 text-[11px] capitalize text-muted-foreground"
        >
          {#if active}
            <StatusDot phase={subagent.phase} />
            <span class="normal-case"
              >{formatSubagentPhase(subagent.phase)}</span
            >
            <span aria-hidden="true">·</span>
            <span class="tabular-nums normal-case"
              >{elapsedLabel(subagent.created_at, clock.now)}</span
            >
            {#if subagent.message_count > 0}
              <span aria-hidden="true">·</span>
              <span class="tabular-nums normal-case"
                >{msgCountLabel(subagent.message_count)}</span
              >
            {/if}
          {:else}
            <CheckCircle2 class="size-3 text-success" />
            <span class="normal-case">finished</span>
            {#if durationMs != null}
              <span aria-hidden="true">·</span>
              <span class="tabular-nums normal-case"
                >took {formatDuration(durationMs)}</span
              >
            {/if}
          {/if}
          {#if subagent.model_key}
            <span aria-hidden="true">·</span>
            <span class="truncate normal-case">{subagent.model_key}</span>
          {/if}
        </span>
      </span>
    {/if}
  </button>
  <button
    type="button"
    class="shrink-0 rounded p-0.5 text-muted-foreground opacity-0 transition-opacity hover:text-foreground focus-visible:opacity-100 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring group-hover:opacity-100"
    title="Open session"
    aria-label="Open subagent session"
    onclick={() => void activateSession(subagent.id)}
  >
    <ArrowRight class={dense ? "size-3" : "size-3.5"} />
  </button>
</div>
