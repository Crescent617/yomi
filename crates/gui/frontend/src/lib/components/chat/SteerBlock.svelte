<script lang="ts">
  /**
   * SteerBlock：会话中途插入的消息（用户 steer / agent 来信 / 后台 shell
   * 通知）。图例卡版式：细边框小盒与正常消息气泡区分，来源名与时间
   * 像图例一样坐在上边框上；正文默认四行截断、长文底部 Chevron 展开。
   * agent 来源的图例是圆角 chip，点击开 QuickLook 只读弹窗（不在名单时
   * 退回跳会话）。
   */
  import {
    Bot,
    ChevronDown,
    Maximize2,
    Terminal,
    UserRound,
  } from "lucide-svelte";
  import { activateSession } from "../../session";
  import { formatMessageTime } from "../../utils";
  import { agentLabel, resolveAgent, shortId } from "./agent-label";
  import { openSubagentPeek } from "./subagent-peek.svelte";
  import { parseSteerMessage } from "./steer-message";
  import UserText from "./UserText.svelte";

  let {
    content,
    created_at,
  }: {
    content: string;
    created_at?: string;
  } = $props();

  let expanded = $state(false);
  let textElement = $state<HTMLDivElement>();
  let isLong = $state(false);
  const parsed = $derived(parseSteerMessage(content));

  const source = $derived(
    (() => {
      switch (parsed.source?.type) {
        case "user":
          return { icon: UserRound, label: "You", color: "text-primary" };
        case "agent":
          return {
            icon: Bot,
            label: agentLabel(parsed.source.id),
            color: "text-info",
          };
        case "shell":
          return {
            icon: Terminal,
            label: `shell ${shortId(parsed.source.id)}`,
            color: "text-muted-foreground",
          };
        default:
          return { icon: UserRound, label: "", color: "text-muted-foreground" };
      }
    })(),
  );

  function openAgent() {
    if (parsed.source?.type !== "agent") return;
    const subagent = resolveAgent(parsed.source.id);
    if (subagent) {
      openSubagentPeek(subagent);
    } else {
      void activateSession(parsed.source.id);
    }
  }

  $effect(() => {
    void parsed.content;
    const element = textElement;
    if (!element) return;

    const measureOverflow = () => {
      if (!expanded) {
        isLong = element.scrollHeight > element.clientHeight + 1;
      }
    };
    measureOverflow();

    const observer = new ResizeObserver(measureOverflow);
    observer.observe(element);
    return () => observer.disconnect();
  });
</script>

<div
  class="relative my-1.5 rounded-md border border-border px-2.5 pb-1.5 pt-3"
  aria-label="Steer message"
  title="Steer message"
>
  <!-- 图例行：absolute + translate-y-1/2 把行的中心钉在卡片上边框上
       （0.5px 以内的偏差小于发丝线宽，不可见），底色块把边框线打断；
       行高或字号变化不需要改任何数值。pt-3 给行留出覆盖空间。 -->
  <div
    class="absolute inset-x-2.5 top-0 flex -translate-y-1/2 items-center gap-1.5 text-[11px] leading-4"
  >
    <span class="flex min-w-0 items-center gap-1 bg-background pr-2">
      <source.icon class="size-3 shrink-0 {source.color}" aria-hidden="true" />
      {#if parsed.source?.type === "agent"}
        <button
          type="button"
          class="group/agent inline-flex max-w-56 shrink items-center gap-1 rounded-full bg-info/10 py-px pl-1.5 pr-1.5 font-medium text-info transition-colors hover:bg-info/20 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          onclick={openAgent}
          title="Quick look"
          aria-label={`Quick look: ${source.label}`}
        >
          <span class="truncate">{source.label}</span>
          <Maximize2
            class="size-2.5 shrink-0 opacity-50 transition-opacity group-hover/agent:opacity-100"
            aria-hidden="true"
          />
        </button>
      {:else if source.label}
        <span class="font-medium {source.color}">{source.label}</span>
      {/if}
    </span>
    {#if created_at}
      <span class="bg-background pl-2">
        <time
          datetime={created_at}
          class="text-[10px] tabular-nums text-muted-foreground/70"
        >
          {formatMessageTime(created_at)}
        </time>
      </span>
    {/if}
  </div>

  <div class="relative min-w-0">
    <div
      class="min-w-0 text-xs leading-relaxed text-foreground/90"
      class:line-clamp-4={!expanded}
      bind:this={textElement}
    >
      <UserText text={parsed.content} compact />
    </div>
    {#if isLong}
      <!-- 展开/收起：贴在正文末行右端、压字显示；收起时左侧渐变把被
           盖住的字收尾，展开后末行是完整正文，不再需要遮罩。 -->
      <button
        type="button"
        class="absolute bottom-0 right-0 flex items-center rounded-r transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring {expanded
          ? 'pl-1'
          : 'bg-linear-to-l from-background via-background/95 to-background/0 pl-5'} {parsed
          .source?.type === 'user'
          ? 'text-primary/70 hover:text-primary'
          : 'text-info/70 hover:text-info'}"
        onclick={() => (expanded = !expanded)}
        aria-expanded={expanded}
        aria-label={expanded
          ? "Collapse steer message"
          : "Expand steer message"}
        title={expanded ? "Collapse" : "Expand"}
      >
        <span class="inline-flex" class:expand-hint={!expanded}>
          <ChevronDown
            class="size-3.5 transition-transform duration-150 {expanded
              ? 'rotate-180'
              : ''}"
            aria-hidden="true"
          />
        </span>
      </button>
    {/if}
  </div>
</div>

<style>
  .expand-hint {
    animation: expand-hint 1.8s ease-in-out infinite;
  }

  @keyframes expand-hint {
    0%,
    100% {
      transform: translateY(-1px);
    }
    50% {
      transform: translateY(1px);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .expand-hint {
      animation: none;
    }
  }
</style>
