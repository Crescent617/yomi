<script lang="ts">
  import { Check, Copy, Terminal } from "lucide-svelte";
  import * as api from "../../api";
  import type { BackgroundShellTask } from "../../api";
  import { clock } from "../../clock.svelte";
  import { showNotification } from "../../state.svelte";
  import { elapsedLabel } from "../layout/status-activity";

  /**
   * 一条后台命令：命令本身、PID 与跑了多久、复制日志路径。
   *
   * 气泡与右侧栏各有一种排法，但「复制日志路径」只有这一处实现——侧栏接管
   * 气泡之后，这个动作不能跟着消失。
   */
  interface Props {
    shell: BackgroundShellTask;
    /** 气泡里的行更宽松，侧栏用紧凑版。 */
    dense?: boolean;
  }
  let { shell, dense = false }: Props = $props();

  let copied = $state(false);
  let resetTimer: ReturnType<typeof setTimeout> | undefined;

  $effect(() => () => {
    if (resetTimer) clearTimeout(resetTimer);
  });

  async function copyLogPath() {
    try {
      await navigator.clipboard.writeText(shell.output_path);
      copied = true;
      if (resetTimer) clearTimeout(resetTimer);
      resetTimer = setTimeout(() => (copied = false), 1500);
    } catch (error) {
      showNotification(
        `Failed to copy shell log path: ${api.errorMessage(error)}`,
        "error",
      );
    }
  }
</script>

<div
  class="flex w-full items-start gap-2 {dense ? 'px-1.5 py-1' : 'px-3 py-2'}"
>
  <Terminal
    class="mt-0.5 size-3 shrink-0 {dense
      ? 'text-muted-foreground'
      : 'text-info'}"
  />
  <span class="min-w-0 flex-1">
    <span
      class="block truncate font-mono text-[11px] {dense
        ? ''
        : 'text-xs font-medium'}"
      title={shell.command}
    >
      {shell.command}
    </span>
    <span class="block truncate text-[10px] text-muted-foreground">
      PID {shell.pid} · {elapsedLabel(shell.started_at, clock.now)}
    </span>
  </span>
  <button
    type="button"
    class="inline-flex h-6 shrink-0 items-center gap-1 rounded px-1.5 text-[10px] text-muted-foreground transition-colors hover:bg-secondary hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
    onclick={() => void copyLogPath()}
    title={`Copy log path: ${shell.output_path}`}
    aria-label={`Copy log path for ${shell.task_id}`}
  >
    {#if copied}
      <Check class="size-3 text-success" />
      <span>Copied</span>
    {:else}
      <Copy class="size-3" />
      <span>Log</span>
    {/if}
  </button>
</div>
