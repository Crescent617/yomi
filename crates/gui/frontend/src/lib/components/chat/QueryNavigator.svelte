<script lang="ts">
  /**
   * 消息区右缘的查询滑轨：收起是一列刻度，悬停展开成一张列表。
   *
   * 它与右侧栏、与气泡那一排都是独立的——宽屏窄屏、侧栏开或不开都在
   * （`md` 以下、只有一条用户消息时不出场）。位置与当前条自己量。
   *
   * 收起的面板只在原地淡出（挪 4px），不往右滑：右边是会话侧栏，滑出去
   * 的那点位移会让淡出从侧栏上扫过一眼（2026-12-08 他报的现象）。
   */
  import type { UserQueryMarker } from "./query-navigator";
  import { MIN_QUERY_MARKERS, pickActiveQuery } from "./query-navigator";

  let {
    scrollContainer,
    messageContent,
    queries,
    onJump,
  }: {
    scrollContainer: HTMLDivElement | null;
    messageContent: HTMLDivElement | null;
    queries: UserQueryMarker[];
    onJump: () => void;
  } = $props();

  let activeId = $state<string | null>(null);
  let expanded = $state(false);
  let stripEl = $state<HTMLDivElement | null>(null);
  let listEl = $state<HTMLOListElement | null>(null);

  let anchors = new Map<string, HTMLElement>();
  let measureFrame: number | null = null;
  let updateFrame: number | null = null;

  function collectAnchors() {
    measureFrame = null;
    if (!messageContent) {
      anchors = new Map();
      activeId = null;
      return;
    }

    const next = new Map<string, HTMLElement>();
    for (const anchor of messageContent.querySelectorAll<HTMLElement>(
      "[data-user-query-id]",
    )) {
      const id = anchor.dataset.userQueryId;
      if (id && !next.has(id)) next.set(id, anchor);
    }
    anchors = next;
    updateActiveQuery();
  }

  function scheduleCollectAnchors() {
    if (measureFrame !== null) return;
    measureFrame = requestAnimationFrame(collectAnchors);
  }

  function updateActiveQuery() {
    updateFrame = null;
    if (!scrollContainer || anchors.size === 0) {
      activeId = null;
      return;
    }

    const containerTop = scrollContainer.getBoundingClientRect().top;
    const tops = new Map<string, number>();
    for (const [id, element] of anchors) {
      tops.set(id, element.getBoundingClientRect().top - containerTop);
    }
    activeId = pickActiveQuery(
      queries,
      tops,
      scrollContainer.clientHeight * 0.2,
      Math.max(
        0,
        scrollContainer.scrollHeight -
          scrollContainer.scrollTop -
          scrollContainer.clientHeight,
      ),
    );
  }

  /** 滚动事件比帧多：一帧最多量一次。 */
  function scheduleUpdateActiveQuery() {
    if (updateFrame !== null) return;
    updateFrame = requestAnimationFrame(updateActiveQuery);
  }

  function jumpToQuery(id: string) {
    const anchor = anchors.get(id);
    if (!scrollContainer || !anchor) return;

    const containerTop = scrollContainer.getBoundingClientRect().top;
    const offset =
      anchor.getBoundingClientRect().top -
      containerTop +
      scrollContainer.scrollTop;
    const reduceMotion = window.matchMedia(
      "(prefers-reduced-motion: reduce)",
    ).matches;
    onJump();
    scrollContainer.scrollTo({
      top: Math.max(0, offset - 16),
      behavior: reduceMotion ? "auto" : "smooth",
    });
    activeId = id;
  }

  function scrollActiveIntoView(container: HTMLElement | null) {
    if (!container || !activeId) return;
    const item = container.querySelector<HTMLElement>(
      `[data-nav-id="${CSS.escape(activeId)}"]`,
    );
    if (!item) return;
    const containerRect = container.getBoundingClientRect();
    const itemRect = item.getBoundingClientRect();
    const delta =
      itemRect.top -
      containerRect.top -
      (container.clientHeight - itemRect.height) / 2;
    if (Math.abs(delta) < 1) return;
    container.scrollTo({ top: container.scrollTop + delta });
  }

  function closeWhenFocusLeaves(event: FocusEvent) {
    const next = event.relatedTarget;
    if (
      !(next instanceof Node) ||
      !(event.currentTarget as HTMLElement).contains(next)
    ) {
      expanded = false;
    }
  }

  /** 标记本身的指纹：换会话或消息变多时它变，量锚点与滚动定位都跟着重来。 */
  const queryKey = $derived(queries.map((query) => query.id).join("|"));

  $effect(() => {
    const id = activeId;
    const isExpanded = expanded;
    // Re-anchor when the query set itself shifts under a stable activeId.
    void queryKey;
    if (!id) return;
    scrollActiveIntoView(stripEl);
    if (isExpanded) scrollActiveIntoView(listEl);
  });

  $effect(() => {
    const container = scrollContainer;
    const content = messageContent;
    if (!container || !content) return;

    const resizeObserver = new ResizeObserver(scheduleCollectAnchors);
    resizeObserver.observe(content);
    container.addEventListener("scroll", scheduleUpdateActiveQuery, {
      passive: true,
    });
    scheduleCollectAnchors();

    return () => {
      resizeObserver.disconnect();
      container.removeEventListener("scroll", scheduleUpdateActiveQuery);
      if (measureFrame !== null) cancelAnimationFrame(measureFrame);
      if (updateFrame !== null) cancelAnimationFrame(updateFrame);
      measureFrame = null;
      updateFrame = null;
      anchors = new Map();
      activeId = null;
    };
  });

  // 换会话或消息变多时重新量：标记本身变了，锚点也得跟着换。
  $effect(() => {
    void queryKey;
    scheduleCollectAnchors();
  });
</script>

{#if queries.length >= MIN_QUERY_MARKERS}
  <nav
    class="group/query-nav absolute right-2 top-1/2 z-20 hidden -translate-y-1/2 md:block"
    class:pointer-events-none={expanded}
    aria-label="User query navigator"
    data-expanded={expanded}
    onmouseenter={() => (expanded = true)}
    onmouseleave={() => (expanded = false)}
    onfocusin={() => (expanded = true)}
    onfocusout={closeWhenFocusLeaves}
  >
    <div
      class="pointer-events-auto absolute right-0 top-1/2 flex w-80 max-h-[min(28rem,calc(100vh-6rem))] -translate-y-1/2 flex-col overflow-hidden rounded-xl border border-border/40 bg-background p-1.5 shadow-sm transition-[transform,opacity] duration-200 ease-out will-change-transform motion-reduce:transition-none {expanded
        ? 'translate-x-0 opacity-100'
        : 'translate-x-1 opacity-0'}"
      class:pointer-events-auto={expanded}
      class:pointer-events-none={!expanded}
      aria-hidden={!expanded}
    >
      <ol
        bind:this={listEl}
        class="query-navigator-list min-h-0 space-y-0.5 overflow-y-auto"
      >
        {#each queries as query (query.id)}
          <li>
            <button
              type="button"
              data-nav-id={query.id}
              class="group/query relative flex w-full items-start overflow-hidden rounded-lg py-2 pl-5 pr-2.5 text-left text-xs leading-relaxed transition-[background-color,color] duration-200 ease-out hover:bg-secondary/70 focus-visible:bg-secondary/70 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring motion-reduce:transition-none {query.id ===
              activeId
                ? 'bg-secondary/45'
                : ''}"
              aria-current={query.id === activeId ? "location" : undefined}
              tabindex={expanded ? 0 : -1}
              onclick={() => jumpToQuery(query.id)}
            >
              <span
                class="absolute left-2 top-1/2 h-0.5 -translate-y-1/2 rounded-full transition-[width,background-color,opacity] duration-200 ease-out group-hover/query:w-2.5 group-hover/query:bg-primary group-hover/query:opacity-100 group-focus-visible/query:w-2.5 group-focus-visible/query:bg-primary group-focus-visible/query:opacity-100 motion-reduce:transition-none {query.id ===
                activeId
                  ? 'w-2 bg-primary opacity-100'
                  : 'w-1 bg-muted-foreground/40 opacity-60'}"
                aria-hidden="true"
              ></span>
              <span
                class="line-clamp-2 min-w-0 text-foreground/85 transition-colors duration-200 group-hover/query:text-foreground group-focus-visible/query:text-foreground motion-reduce:transition-none"
                >{query.label}</span
              >
            </button>
          </li>
        {/each}
      </ol>
    </div>

    <!-- Cap the compact strip at 30 ticks: 30*6px + 29*2px gaps + 8px padding = 246px. -->
    <div
      bind:this={stripEl}
      class="query-navigator-strip pointer-events-auto flex max-h-[min(15.375rem,calc(100vh-6rem))] min-h-9 min-w-6 cursor-default flex-col items-end gap-0.5 overflow-y-auto rounded-md px-1.5 py-1 transition-colors [justify-content:safe_center] hover:bg-secondary/70 motion-reduce:transition-none"
      aria-label={`Show all ${queries.length} user queries`}
    >
      {#each queries as query, index (query.id)}
        <button
          type="button"
          data-nav-id={query.id}
          class="flex h-1.5 min-w-3 shrink-0 items-center justify-end rounded-full focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          aria-label={`Jump to query: ${query.label}`}
          title={`Jump to query: ${query.label}`}
          tabindex={expanded ? -1 : 0}
          onclick={(event) => {
            event.stopPropagation();
            jumpToQuery(query.id);
          }}
        >
          <span
            class="rounded-full transition-[width,height,background-color] motion-reduce:transition-none {query.id ===
            activeId
              ? 'h-0.5 w-3 bg-primary'
              : (index + 1) % 10 === 0
                ? 'h-1 w-2 bg-muted-foreground/45'
                : 'h-0.5 w-2 bg-muted-foreground/45'}"
            aria-hidden="true"
          ></span>
        </button>
      {/each}
    </div>
  </nav>
{/if}

<style>
  .query-navigator-list,
  .query-navigator-strip {
    scrollbar-width: none;
  }

  .query-navigator-list::-webkit-scrollbar,
  .query-navigator-strip::-webkit-scrollbar {
    display: none;
  }
</style>
