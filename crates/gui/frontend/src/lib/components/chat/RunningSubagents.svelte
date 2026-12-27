<script lang="ts">
  /**
   * Agents 气泡弹层：窄窗口无右栏时的 Agents 视图。与右栏共用 SubagentRow：
   * Running 组在前，Finished 组按最近活动倒序在后；行点击开 QuickLook。
   */
  import type { SubagentInfo } from "../../api";
  import SubagentRow from "./SubagentRow.svelte";
  import { partitionSubagents } from "./running-subagents";

  let { subagents }: { subagents: SubagentInfo[] } = $props();

  const parts = $derived(partitionSubagents(subagents));
</script>

<div class="py-1">
  {#if parts.running.length === 0 && parts.finished.length === 0}
    <p class="px-3 py-2 text-[11px] text-muted-foreground">
      No subagents on this session.
    </p>
  {/if}
  {#each parts.running as subagent (subagent.id)}
    <SubagentRow {subagent} />
  {/each}
  {#if parts.finished.length > 0}
    <div class="mx-3 my-1 border-t border-border/60"></div>
    <p class="micro-label px-3 pb-0.5 pt-1 text-muted-foreground">Finished</p>
    {#each parts.finished as subagent (subagent.id)}
      <SubagentRow {subagent} />
    {/each}
  {/if}
</div>
