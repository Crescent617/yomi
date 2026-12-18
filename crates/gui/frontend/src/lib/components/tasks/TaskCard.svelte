<script lang="ts">
  import { ShieldQuestion } from "lucide-svelte";
  import type { TaskSummary } from "../../api";
  import {
    accent,
    inlineText,
    lastLine,
    outcomeMissing,
    lastTouched,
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
</script>

<div
  data-testid="task-card"
  class="group relative overflow-hidden rounded-lg border bg-card transition-all duration-150 {selected
    ? 'border-primary/50 shadow-sm'
    : 'border-border hover:-translate-y-px hover:border-primary/30 hover:shadow-sm'}"
>
  <span
    class="absolute inset-y-0 left-0 w-[3px] {accent(task)}"
    aria-hidden="true"
  ></span>
  <button
    type="button"
    onclick={() => onselect(task.id)}
    class="block w-full px-4 py-3 text-left focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
  >
    <div class="flex items-center justify-between gap-2">
      <span class="flex min-w-0 items-center gap-2">
        <span
          class="flex shrink-0 items-center gap-1.5 rounded px-1.5 py-0.5 text-[10px] font-medium uppercase tracking-wide {statusPill(
            task,
          )}"
        >
          {#if summary.running}
            <span class="size-1 animate-pulse rounded-full bg-info"></span>
          {/if}
          {task.status}
          {#if outcomeMissing(summary)}
            <span
              class="ml-1 font-normal normal-case text-warning"
              title="The turn ended without a closing status">no outcome</span
            >
          {/if}
        </span>
        <span
          class="font-mono text-xs tabular-nums text-muted-foreground"
          data-testid="task-id">#{task.id}</span
        >
      </span>
      <span class="shrink-0 text-[11px] tabular-nums text-muted-foreground"
        >{live ? `running ${live}` : relative(lastTouched(summary), now)}</span
      >
    </div>
    <p class="mt-1.5 line-clamp-2 text-sm font-medium leading-snug">
      {inlineText(task.title)}
    </p>

    {#if task.status === "blocked" && task.blocked_reason}
      <div
        class="mt-1.5 flex items-start gap-1.5 text-[11px] leading-snug text-warning"
      >
        <ShieldQuestion class="mt-px size-3.5 shrink-0" />
        <p class="line-clamp-2 min-w-0 flex-1">
          {inlineText(task.blocked_reason)}
        </p>
      </div>
    {:else if lastLine(summary)}
      <p
        class="mt-1.5 line-clamp-2 text-xs leading-relaxed text-muted-foreground"
      >
        {preview(lastLine(summary) ?? "")}
      </p>
    {:else if task.body.trim()}
      <p
        class="mt-1.5 line-clamp-2 text-xs leading-relaxed text-muted-foreground"
      >
        {preview(task.body)}
      </p>
    {/if}
  </button>
</div>
