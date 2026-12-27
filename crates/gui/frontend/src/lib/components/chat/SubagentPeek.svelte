<script lang="ts">
  /**
   * Subagent QuickLook：点 AgentCard 或 Agents 行时在右侧滑出的只读消息流。
   *
   * 只读、不承载输入（ask 已下线）——需要 steer / 接管时走右上角
   * "Open as session" 进完整会话。轮询 getMessages 跟随流式进展；
   * 消息分组与活动组直接复用主会话的 buildDisplayItems / ActivityGroup，
   * thinking 与工具相连的收进可折叠组，观感一致。
   */
  import { Bot, Maximize2, X } from "lucide-svelte";
  import { fly } from "svelte/transition";
  import { untrack } from "svelte";
  import * as api from "../../api";
  import type { Message } from "../../state.svelte";
  import {
    hasText,
    parseSessionMessages,
    textFromBlocks,
    activateSession,
  } from "../../session";
  import { parseAttachments } from "../../attachments";
  import { stripEndTurnMarker } from "../../end-turn-marker";
  import { clock } from "../../clock.svelte";
  import { elapsedLabel } from "../layout/status-activity";
  import StatusDot from "../layout/StatusDot.svelte";
  import ActivityGroup from "./ActivityGroup.svelte";
  import AttachmentChips from "./AttachmentChips.svelte";
  import ErrorBubble from "./ErrorBubble.svelte";
  import SteerBlock from "./SteerBlock.svelte";
  import TextBlock from "./TextBlock.svelte";
  import {
    buildDisplayItems,
    keyDisplayItems,
    liveActivityIndex,
  } from "./display-items";
  import type { ActivityGroupOverride } from "./activity-expansion";
  import { closeSubagentPeek, subagentPeek } from "./subagent-peek.svelte";
  import { isActiveSessionPhase } from "../../session-phase";
  import {
    formatSubagentPhase,
    msgCountLabel,
    subagentDescription,
  } from "./running-subagents";

  const POLL_MS = 2500;

  let messages = $state<Message[]>([]);
  let phase = $state("");
  let title = $state<string | null>(null);
  let modelKey = $state<string | null>(null);
  let createdAt = $state("");
  let messageCount = $state(0);
  let loading = $state(false);
  let stopped = $state(false);
  let scrollRef = $state<HTMLDivElement | null>(null);
  let stickToBottom = $state(true);
  let pollTimer: ReturnType<typeof setInterval> | undefined;
  let loadSeq = 0;
  let consecutiveErrors = 0;

  const target = $derived(subagentPeek.target);

  async function load() {
    if (!target) return;
    loading = messages.length === 0;
    const seq = ++loadSeq;
    try {
      const [page, info] = await Promise.all([
        api.getMessages(target.id, null, 100),
        api.getSession(target.id),
      ]);
      // 切换目标后旧请求的响应不再落地，避免串台。
      if (seq !== loadSeq) return;
      consecutiveErrors = 0;
      messages = parseSessionMessages(page.messages);
      phase = info.phase;
      title = info.title;
      modelKey = info.model_key;
      createdAt = info.created_at;
      messageCount = info.message_count;
    } catch (error) {
      if (seq !== loadSeq) return;
      console.error("Failed to load subagent stream:", error);
      // 会话被回收等持续性失败：三连后停表，不再每 2.5s 重试空转；
      // footer 提示 + Retry 可手动恢复。
      consecutiveErrors += 1;
      if (consecutiveErrors >= 3) {
        stopped = true;
        if (pollTimer) {
          clearInterval(pollTimer);
          pollTimer = undefined;
        }
      }
    } finally {
      if (seq === loadSeq) loading = false;
    }
  }

  $effect(() => {
    // 切换即失效在途请求（先于新 load 的 seq++）：否则 effect flush 与
    // 旧 fetch 续体同为 microtask 排队时，旧响应可能先落地在清空之后、
    // 新 load 启动之前，造成一次串台闪现。
    loadSeq += 1;
    if (!target) {
      messages = [];
      return;
    }
    stickToBottom = true;
    // 切目标先清空，旧会话内容不在新 header 下闪现。
    messages = [];
    phase = "";
    title = null;
    consecutiveErrors = 0;
    expansionOverrides = {};
    stopped = false;
    // load 同步段会读 messages/target——必须 untrack，否则写入反过来
    // 触发本 effect 自转（Svelte 5 的同步追踪陷阱）。
    void untrack(() => load());
  });

  // 轮询跟随流式进展；phase 落定后停表，挂着面板不再空转 RPC。
  $effect(() => {
    if (!target) return;
    const active = phase === "" || isActiveSessionPhase(phase);
    if (!active) {
      if (pollTimer) {
        clearInterval(pollTimer);
        pollTimer = undefined;
      }
      return;
    }
    if (!pollTimer) {
      pollTimer = setInterval(() => void load(), POLL_MS);
    }
    return () => {
      if (pollTimer) {
        clearInterval(pollTimer);
        pollTimer = undefined;
      }
    };
  });

  // esc 关闭；面板打开期间不让按键落到底层输入框。
  $effect(() => {
    if (!target) return;
    function onKeydown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.stopPropagation();
        closeSubagentPeek();
      }
    }
    window.addEventListener("keydown", onKeydown, true);
    return () => window.removeEventListener("keydown", onKeydown, true);
  });

  function openAsSession() {
    if (!target) return;
    const id = target.id;
    closeSubagentPeek();
    void activateSession(id);
  }

  function retry() {
    if (!target || !stopped) return;
    consecutiveErrors = 0;
    stopped = false;
    if (!pollTimer) {
      pollTimer = setInterval(() => void load(), POLL_MS);
    }
    void load();
  }

  function onScroll() {
    const el = scrollRef;
    if (!el) return;
    stickToBottom = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
  }

  $effect(() => {
    // track messages 引用（每次轮询都是新数组），流式文本与状态
    // 原位更新同样触发重钉；只 track length 会漏同长度更新。
    void messages;
    const el = scrollRef;
    if (!el || !stickToBottom) return;
    queueMicrotask(() => {
      el.scrollTop = el.scrollHeight;
    });
  });

  // 打开时焦点移入面板，键盘用户 tab 起点在 dialog 内。
  let closeButtonRef = $state<HTMLButtonElement | null>(null);
  $effect(() => {
    if (!target) return;
    closeButtonRef?.focus();
  });

  // 首条用户消息的 id（委派任务原文）；预计算避免每条 user 消息
  // 都向前扫一遍。
  const firstUserId = $derived(
    messages.find((message) => message.type === "user")?.id,
  );

  // 与主会话同一套 display items；展开状态按组 key 记在本地面板里。
  let expansionOverrides = $state<Record<string, ActivityGroupOverride>>({});
  const items = $derived(keyDisplayItems(buildDisplayItems(messages, false)));
  const activityActive = $derived(phase === "" || isActiveSessionPhase(phase));
  const lastActivityIndex = $derived(
    items.findLastIndex((item) => item.type === "action_group"),
  );
  const liveIndex = $derived(activityActive ? liveActivityIndex(items) : -1);
</script>

{#if target}
  <!-- 透明背板：点外部关闭 -->
  <button
    type="button"
    tabindex="-1"
    aria-label="Close subagent preview"
    class="fixed inset-0 z-40 cursor-default"
    onclick={() => closeSubagentPeek()}
  ></button>

  <div
    class="fixed inset-y-0 right-0 z-50 flex w-[480px] max-w-[94vw] flex-col border-l border-border bg-background shadow-xl"
    transition:fly={{ x: 24, duration: 160 }}
    role="dialog"
    aria-label={`Subagent preview: ${title ?? subagentDescription(target)}`}
  >
    <header
      class="flex h-12 shrink-0 items-center gap-2.5 border-b border-border/70 px-3"
    >
      <span
        class="flex size-7 shrink-0 items-center justify-center rounded-md bg-info/10 text-info"
      >
        <Bot class="size-4" />
      </span>
      <div class="min-w-0 flex-1">
        <div class="truncate text-sm font-medium text-foreground">
          {title?.trim() || subagentDescription(target)}
        </div>
        <div
          class="flex items-center gap-1.5 text-[11px] capitalize text-muted-foreground"
        >
          <StatusDot {phase} />
          {formatSubagentPhase(phase) || "…"}
          {#if modelKey}
            <span aria-hidden="true">·</span>
            <span class="truncate normal-case">{modelKey}</span>
          {/if}
          {#if phase === "" || isActiveSessionPhase(phase)}
            <span aria-hidden="true">·</span>
            <span class="tabular-nums normal-case"
              >{elapsedLabel(createdAt || target.created_at, clock.now)}</span
            >
          {:else if target.message_count > 0 || messageCount > 0}
            <!-- 两个来源（父会话名单 / 本会话直查）刷新时机不同，取大。 -->
            <span aria-hidden="true">·</span>
            <span class="tabular-nums normal-case"
              >{msgCountLabel(
                Math.max(target.message_count, messageCount),
              )}</span
            >
          {/if}
        </div>
      </div>
      <button
        type="button"
        class="inline-flex h-7 shrink-0 items-center gap-1 rounded-md border border-border px-2 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-primary/10 hover:text-primary focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        onclick={openAsSession}
        title="Open as session"
        aria-label="Open as session"
      >
        <Maximize2 class="size-3" />
        <span class="hidden sm:inline">Open as session</span>
      </button>
      <button
        type="button"
        bind:this={closeButtonRef}
        class="inline-flex size-7 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors hover:bg-secondary/70 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        onclick={() => closeSubagentPeek()}
        title="Close (esc)"
        aria-label="Close subagent preview"
      >
        <X class="size-4" />
      </button>
    </header>

    <div
      bind:this={scrollRef}
      onscroll={onScroll}
      class="min-h-0 flex-1 space-y-1 overflow-y-auto px-3 py-2"
    >
      {#if loading}
        <p class="px-1 py-3 text-[11px] text-muted-foreground">
          Loading stream…
        </p>
      {:else if items.length === 0}
        <p class="px-1 py-3 text-[11px] text-muted-foreground">
          {stopped ? "Couldn't load the subagent stream." : "Nothing here yet."}
        </p>
      {:else}
        <!-- 与主会话同一套 display items / ActivityGroup：thinking 与工具
          相连的收进可折叠活动组，观感一致。 -->
        {#each items as item, itemIndex (item.key)}
          {#if item.type === "error_group"}
            <ErrorBubble messages={item.messages} />
          {:else if item.type === "message"}
            {@const msg = item.message}
            {#if msg.type === "user"}
              {@const kind = msg.id === firstUserId ? "delegation" : "you"}
              <div
                class="rounded-md px-2.5 py-1.5 {kind === 'delegation'
                  ? 'bg-info/5'
                  : 'bg-primary/5'}"
              >
                <span class="micro-label text-muted-foreground"
                  >{kind === "delegation" ? "Delegation" : "You"}</span
                >
                <p
                  class="mt-0.5 whitespace-pre-wrap text-xs leading-relaxed text-foreground"
                >
                  {textFromBlocks(msg.content)}
                </p>
              </div>
            {:else if msg.type === "steer"}
              <SteerBlock
                content={textFromBlocks(msg.content)}
                created_at={msg.created_at}
              />
            {:else if msg.type === "interrupted"}
              <p
                class="px-1 py-1 text-center text-[10px] uppercase tracking-wide text-muted-foreground"
              >
                Interrupted
              </p>
            {:else if msg.type === "assistant"}
              {@const parsed = parseAttachments(
                stripEndTurnMarker(textFromBlocks(msg.content)),
              )}
              <div class="text-sm leading-relaxed text-foreground">
                <TextBlock content={parsed.cleaned} />
              </div>
              {#if parsed.paths.length > 0}
                <AttachmentChips paths={parsed.paths} session_id={target.id} />
              {/if}
            {/if}
          {:else}
            <div class="group relative -mb-2 space-y-1">
              <ActivityGroup
                messages={item.messages}
                isActiveActivity={itemIndex === liveIndex}
                isLatestActivity={itemIndex === lastActivityIndex}
                expansionOverride={expansionOverrides[item.key] ?? null}
                onExpansionOverride={(override) =>
                  (expansionOverrides[item.key] = override)}
              />
              {#each item.messages as groupMessage, messageIndex (`${groupMessage.type}-${groupMessage.id}-${messageIndex}`)}
                {#if groupMessage.type === "assistant" && hasText(groupMessage.content)}
                  <div class="text-sm leading-relaxed text-foreground">
                    <TextBlock
                      content={parseAttachments(
                        stripEndTurnMarker(
                          textFromBlocks(groupMessage.content),
                        ),
                      ).cleaned}
                    />
                  </div>
                {/if}
              {/each}
            </div>
          {/if}
        {/each}
      {/if}
    </div>

    <footer
      class="flex h-8 shrink-0 items-center justify-between gap-2 border-t border-border/70 px-3 text-[10px] text-muted-foreground"
    >
      {#if stopped}
        <span class="flex min-w-0 items-center gap-1.5">
          <span class="truncate">Preview stopped updating</span>
          <button
            type="button"
            class="shrink-0 font-medium text-info transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
            onclick={retry}
          >
            Retry
          </button>
        </span>
      {:else}
        <span>Read-only preview</span>
      {/if}
      <span class="flex shrink-0 items-center gap-3">
        <span class="hidden sm:inline">esc to close</span>
        <button
          type="button"
          class="transition-colors hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
          onclick={openAsSession}
        >
          Open full session
        </button>
      </span>
    </footer>
  </div>
{/if}
