<script lang="ts">
  /**
   * ErrorBubble：错误消息。与 steer 同一图例卡语言（细边框盒 + 骑边框的
   * 来源行），红色系表达严重度；多条错误收进卡内列表，图例行点击展开。
   * 列表按内容去重（重试常连出 identical 错误），重复次数缀 ×N；单条
   * 超长（stack trace 一类）默认截断，点正文展开。
   */
  import { AlertCircle, ChevronDown } from "lucide-svelte";
  import type { ErrorMessage } from "../../state.svelte";
  import { formatMessageTime } from "../../utils";
  import { dedupeErrors } from "./display-items";

  let { messages }: { messages: ErrorMessage[] } = $props();

  let expanded = $state(false);
  const isGroup = $derived(messages.length > 1);
  const latest = $derived(messages.at(-1));
  const entries = $derived(dedupeErrors(messages));

  let singleEl = $state<HTMLParagraphElement>();
  let singleClamped = $state(false);

  // 单条错误超过四行才提示 more；内容固定，一次布局测量即可。
  $effect(() => {
    const el = singleEl;
    if (!el) return;
    singleClamped = el.scrollHeight > el.clientHeight + 1;
  });
</script>

<div
  class="relative my-1.5 rounded-md border border-error/60 px-2.5 pb-1.5 pt-3"
  aria-label="Error message"
>
  <!-- 图例行：absolute + translate-y-1/2 把行的中心钉在卡片上边框上，
       底色块把边框线打断；行高或字号变化不需要改任何数值。 -->
  <div
    class="absolute inset-x-2.5 top-0 flex -translate-y-1/2 items-center gap-1.5 text-[11px] leading-4"
  >
    {#if isGroup}
      <button
        type="button"
        class="flex min-w-0 flex-1 items-center gap-1 bg-background pr-2 text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        onclick={() => (expanded = !expanded)}
        aria-expanded={expanded}
      >
        <AlertCircle class="size-3 shrink-0 text-error" aria-hidden="true" />
        <span class="shrink-0 font-medium text-error"
          >{messages.length} errors</span
        >
        <span class="min-w-0 flex-1 truncate text-muted-foreground/80">
          {latest?.content}
        </span>
        <ChevronDown
          class="size-3 shrink-0 text-muted-foreground transition-transform duration-150 {expanded
            ? 'rotate-180'
            : ''}"
          aria-hidden="true"
        />
      </button>
    {:else}
      <span class="flex items-center gap-1 bg-background pr-2">
        <AlertCircle class="size-3 shrink-0 text-error" aria-hidden="true" />
        <span class="font-medium text-error">Error</span>
      </span>
    {/if}
    {#if latest?.created_at}
      <span class="bg-background pl-2">
        <time
          datetime={latest.created_at}
          class="text-[10px] tabular-nums text-muted-foreground/70"
        >
          {formatMessageTime(latest.created_at)}
        </time>
      </span>
    {/if}
  </div>

  {#if isGroup}
    {#if expanded}
      <div class="divide-y divide-border/50">
        {#each entries as entry (entry.content)}
          <div class="flex items-start gap-2 py-1">
            {#if entry.at}
              <time
                datetime={entry.at}
                class="w-10 shrink-0 pt-0.5 text-[10px] tabular-nums text-muted-foreground"
              >
                {formatMessageTime(entry.at)}
              </time>
            {/if}
            <span
              class="min-w-0 whitespace-pre-wrap break-words text-xs leading-relaxed text-foreground/90"
            >
              {entry.content}
              {#if entry.count > 1}
                <span class="text-muted-foreground/80">×{entry.count}</span>
              {/if}
            </span>
          </div>
        {/each}
      </div>
    {:else if latest}
      <p class="line-clamp-2 text-xs leading-relaxed text-muted-foreground">
        {latest.content}
      </p>
    {/if}
  {:else if latest}
    <!-- 单条也可能很长（stack trace 一类）：默认截断，点正文展开/收起。 -->
    <div
      role="button"
      tabindex="0"
      onclick={() => (expanded = !expanded)}
      onkeydown={(event) => {
        if (event.key === "Enter" || event.key === " ") {
          event.preventDefault();
          expanded = !expanded;
        }
      }}
      class="block w-full cursor-pointer text-left focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
      aria-expanded={expanded}
    >
      <p
        bind:this={singleEl}
        class="whitespace-pre-wrap break-words text-xs leading-relaxed text-foreground/90"
        class:line-clamp-4={!expanded}
      >
        {latest.content}
        {#if !expanded && singleClamped}
          <span class="text-info">more</span>
        {/if}
      </p>
      {#if expanded}
        <span class="text-[11px] text-info">Show less</span>
      {/if}
    </div>
  {/if}
</div>
