<script lang="ts">
  import type { TaskSummary } from "../../api";
  import { clock } from "../../clock.svelte";
  import { relative, runningFor, statusPill } from "./format";

  /**
   * 一条任务在窄容器里的样子：标题占满左侧，第二行是编号和最近动静，阻塞的
   * 才贴一个状态条（列表里只有未结案的任务，逐行写 OPEN 等于什么都没说）。
   * 会话气泡和右侧栏共用这一行，免得两处各写一遍再慢慢漂移。
   */
  interface Props {
    summary: TaskSummary;
    onselect: (id: number) => void;
    /** 卡片/抽屉里的行更宽松一点，气泡和侧栏用默认的紧凑间距。 */
    dense?: boolean;
    /** 阻塞的任务多了「在等什么」一行。 */
    showBlockedReason?: boolean;
  }
  let {
    summary,
    onselect,
    dense = false,
    showBlockedReason = true,
  }: Props = $props();

  const blocked = $derived(summary.task.status === "blocked");
  /** 在跑就写「跑了多久」，比干写一句 running 有信息。 */
  const ranFor = $derived(runningFor(summary, clock.now));
</script>

<button
  type="button"
  class="group flex w-full items-start gap-2 rounded-md text-left transition-colors hover:bg-secondary/60 {dense
    ? 'px-2 py-1'
    : 'px-2 py-1.5'}"
  onclick={() => onselect(summary.task.id)}
  title="Open in the Tasks panel"
>
  <span class="min-w-0 flex-1">
    <span class="block truncate text-xs leading-snug">{summary.task.title}</span
    >
    <span class="block truncate text-[10px] text-muted-foreground">
      #{summary.task.id} · {summary.running
        ? `running ${ranFor ?? ""}`.trim()
        : relative(
            summary.last?.created_at ?? summary.task.updated_at,
            clock.now,
          )}
    </span>
    {#if blocked && showBlockedReason && summary.task.blocked_reason}
      <span class="mt-0.5 block truncate text-[10px] text-warning">
        {summary.task.blocked_reason}
      </span>
    {/if}
  </span>
  {#if blocked}
    <span
      class="mt-0.5 shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium uppercase tracking-wide {statusPill(
        summary.task,
      )}">{summary.task.status}</span
    >
  {/if}
</button>
