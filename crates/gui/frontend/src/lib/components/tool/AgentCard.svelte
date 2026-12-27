<script lang="ts">
  /**
   * AgentCard：agent 工具调用的专用行（v2 紧凑版）。
   *
   * 与通用工具行同排在 activity trail 里，但身份不同：图标是机器人，
   * 任务是标题，状态（打字点/对勾/叉 + 耗时 + 消息数）收在标题行右侧；
   * 完成后结果摘要以两行灰墨正文常显，more 展开全文与原始 prompt；
   * 失败红字同理。点行体开 QuickLook 只读弹窗，Open 进完整会话。
   */
  import { ArrowRight, Bot, CheckCircle2, XCircle } from "lucide-svelte";
  import type { ToolCall } from "../../state.svelte";
  import { getActiveSession } from "../../state.svelte";
  import { activateSession } from "../../session";
  import { clock } from "../../clock.svelte";
  import { elapsedLabel } from "../layout/status-activity";
  import StatusDot from "../layout/StatusDot.svelte";
  import ToolBody from "./ToolBody.svelte";
  import { extractTarget } from "./tool-utils";
  import { formatElapsed } from "../../utils";
  import { openSubagentPeek } from "../chat/subagent-peek.svelte";
  import { msgCountLabel } from "../chat/running-subagents";

  let {
    tool,
    isFirst = false,
    isLast = false,
  }: { tool: ToolCall; isFirst?: boolean; isLast?: boolean } = $props();

  let expanded = $state(false);

  const description = $derived(
    extractTarget(tool.tool_name, tool.arguments ?? "") || "Agent task",
  );
  const subagent = $derived(
    getActiveSession()?.subagents.find(
      (item) => item.id === tool.subagent_session_id,
    ),
  );
  const running = $derived(tool.status === "running");
  const failed = $derived(tool.status === "failed");
  const excerpt = $derived((tool.output ?? "").trim());

  function statusColor(): string {
    if (running) return "bg-primary";
    if (failed) return "bg-error";
    return "bg-success";
  }

  function openTarget() {
    if (subagent) {
      openSubagentPeek(subagent);
    } else if (tool.subagent_session_id) {
      void activateSession(tool.subagent_session_id);
    } else {
      // 刚派出尚未挂上 session id（或名单已回收）时没有可去的会话，
      // 退为就地展开看参数与输出，入口不至于死掉。
      expanded = !expanded;
    }
  }

  let excerptEl = $state<HTMLParagraphElement>();
  let excerptClamped = $state(false);

  // 摘要超过两行才显示 more；工具完成后输出固定，一次布局测量即可。
  $effect(() => {
    const el = excerptEl;
    if (!el) return;
    excerptClamped = el.scrollHeight > el.clientHeight + 1;
  });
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
        {#if running}
          <span class="relative flex size-1.5 items-center justify-center">
            <span
              class="absolute size-2 rounded-full bg-primary/70 motion-safe:animate-ping"
            ></span>
            <span class="relative size-1.5 rounded-full bg-primary"></span>
          </span>
        {:else}
          <span class="size-1.5 rounded-full {statusColor()}"></span>
        {/if}
      </span>
    </span>
  </div>

  <div class="min-w-0 flex-1 py-0.5">
    <div
      class="group flex min-h-7 items-center gap-2 rounded-md px-0.5 transition-colors hover:bg-secondary/40"
    >
      <button
        type="button"
        onclick={openTarget}
        class="flex min-w-0 flex-1 items-center gap-2 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        title={subagent ? "Quick look" : description}
        aria-label={`Subagent: ${description}`}
        aria-expanded={subagent ? undefined : expanded}
      >
        <span
          class="flex size-[22px] shrink-0 items-center justify-center rounded-md bg-info/10 text-info"
        >
          <Bot class="size-3.5" />
        </span>
        <span class="min-w-0 truncate text-[13px] font-medium text-foreground">
          {description}
        </span>
        <span class="flex shrink-0 items-center gap-1.5">
          {#if running && subagent}
            <StatusDot phase={subagent.phase} />
            <span class="tabular-nums text-[11px] text-muted-foreground">
              {elapsedLabel(subagent.created_at, clock.now)}
            </span>
            {#if subagent.message_count > 0}
              <span class="tabular-nums text-[11px] text-muted-foreground">
                {msgCountLabel(subagent.message_count)}
              </span>
            {/if}
          {:else if running}
            <span class="text-[11px] text-muted-foreground">running…</span>
          {:else if failed}
            <XCircle class="size-3 text-error" />
            {#if tool.elapsed_ms}
              <span class="tabular-nums text-[11px] text-muted-foreground">
                {formatElapsed(tool.elapsed_ms)}
              </span>
            {/if}
          {:else}
            <CheckCircle2 class="size-3 text-success" />
            {#if tool.elapsed_ms}
              <span class="tabular-nums text-[11px] text-muted-foreground">
                {formatElapsed(tool.elapsed_ms)}
              </span>
            {/if}
          {/if}
        </span>
      </button>

      {#if tool.subagent_session_id}
        <button
          type="button"
          onclick={() => void activateSession(tool.subagent_session_id!)}
          class="inline-flex h-6 shrink-0 items-center gap-1 rounded px-1.5 text-[11px] font-medium text-muted-foreground opacity-0 transition-all hover:bg-primary/10 hover:text-primary focus-visible:opacity-100 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring group-hover:opacity-100"
          title="Open session"
          aria-label="Open subagent session"
        >
          <span class="hidden sm:inline">Open</span>
          <ArrowRight class="size-3" />
        </button>
      {/if}
    </div>

    {#if !expanded && !running && excerpt}
      <!-- 失败时错误文本也在 output 块里（kernel 不把 error 单独下发，
        ToolMessage 无 error 字段），只是换红字。 -->
      <div class="px-0.5 pb-0.5 pl-[30px]">
        <!-- 非 button 容器：WKWebView 首次布局会忽略 button 内层的
          line-clamp 裁剪，按全文撑高（见 yomi-gui-mock-verify skill）。 -->
        <div
          role="button"
          tabindex="0"
          onclick={() => (expanded = true)}
          onkeydown={(event) => {
            if (event.key === "Enter" || event.key === " ") {
              event.preventDefault();
              expanded = true;
            }
          }}
          class="block w-full cursor-pointer text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          aria-expanded={false}
        >
          <p
            bind:this={excerptEl}
            class="line-clamp-2 text-[11.5px] leading-[17px] {failed
              ? 'text-error'
              : 'text-foreground/80'}"
          >
            {excerpt}{#if excerptClamped}
              <span class="text-info">more</span>{/if}
          </p>
        </div>
      </div>
    {:else if expanded}
      <ToolBody {tool} embedded />
      <button
        type="button"
        onclick={() => (expanded = false)}
        class="ml-[30px] rounded px-1 text-[11px] text-info transition-colors hover:bg-secondary/60 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      >
        Show less
      </button>
    {/if}
  </div>
</div>
