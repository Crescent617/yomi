<script lang="ts">
  import { ShieldQuestion } from "lucide-svelte";
  import type { TaskSummary } from "../../api";
  import {
    lastLine,
    lastTouched,
    outcomeMissing,
    preview,
    relative,
    runningFor,
    statusPill,
  } from "./format";

  interface Props {
    summary: TaskSummary;
    selected: boolean;
    /** 面板的时钟：让「跑了多久」「刚刚」随时间重算。 */
    now: number;
    onselect: (id: number) => void;
  }

  let { summary, selected, now, onselect }: Props = $props();

  const task = $derived(summary.task);
  const live = $derived(runningFor(summary, now));
  const line = $derived(lastLine(summary));
</script>

<button
  type="button"
  data-testid="task-row"
  onclick={() => onselect(task.id)}
  class="grid w-full grid-cols-[7.5rem_1fr_12rem] items-center gap-3 border-b border-l-2 border-border px-3 py-2 text-left transition-colors last:border-b-0 hover:bg-secondary/40 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring max-md:grid-cols-[7rem_1fr] {selected
    ? 'border-l-primary/60 bg-secondary/50'
    : 'border-l-transparent'}"
>
  <span class="flex min-w-0 items-center gap-2">
    <span
      class="size-1.5 shrink-0 rounded-full {summary.running
        ? 'bg-info animate-pulse'
        : 'bg-border'}"
    ></span>
    <span
      class="truncate rounded px-1.5 py-0.5 text-[10px] font-medium uppercase tracking-wide {statusPill(
        task,
      )}">{task.status}</span
    >
  </span>
  <span class="flex min-w-0 items-start gap-2">
    <span
      class="min-w-10 shrink-0 text-right font-mono text-xs leading-5 tabular-nums text-muted-foreground"
      data-testid="task-id">#{task.id}</span
    >
    <span class="min-w-0 flex-1">
      <span class="block truncate text-sm">{task.title}</span>
      {#if task.status === "blocked" && task.blocked_reason}
        <span
          class="mt-0.5 flex items-center gap-1 truncate text-[11px] text-warning"
        >
          <ShieldQuestion class="size-3 shrink-0" />
          <span class="truncate">{task.blocked_reason}</span>
        </span>
      {:else if line}
        <span class="mt-0.5 block truncate text-[11px] text-muted-foreground"
          >{preview(line)}</span
        >
      {/if}
    </span>
  </span>
  <span
    class="flex flex-col items-end gap-0.5 text-[11px] leading-tight text-muted-foreground max-md:hidden"
  >
    {#if live}
      <span class="inline-flex items-center gap-1 text-info"
        >running {live}</span
      >
    {:else}
      <span>{relative(lastTouched(summary), now)}</span>
    {/if}
    {#if outcomeMissing(summary)}
      <span
        class="text-[10px] text-warning"
        title="The turn ended without a closing status">no outcome</span
      >
    {/if}
  </span>
</button>
